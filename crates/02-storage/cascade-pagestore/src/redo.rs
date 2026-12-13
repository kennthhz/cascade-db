//! The seam between the page store and redo. The store owns everything
//! around the pages — ingest, the redo chains, the doublewrite batch,
//! the manifest — and is deliberately blind to what a page *means*. What
//! a record does to which page is [`RedoPlan`]'s, and the page store
//! ships one plan: [`HeapInsertRedo`], the heap-insert family over
//! `cascade-redo`.
//!
//! The seam exists for one reason: the contract crate's conformance suite
//! drives records whose cells are a test shape, not `cascade-page` cells
//! (§4.10 — `cascade-storage-api` never depends on `cascade-redo`). With
//! the plan injected, the *same* store code that serves real heap pages
//! runs that suite, so the suite exercises the store — catch-up, as-of
//! reads, `TooOld`, `BeyondDurable`, scope administration — and not a
//! parallel test implementation of it. Real redo has its own tests: the §10
//! differential and crash suites.
//!
//! Since the redo chains (§6.2, slice 2) the seam has two halves instead
//! of one. **Routing at ingest** ([`RedoPlan::route`]) names the page a
//! record's changes will land on, WITHOUT applying anything — the chain
//! is keyed by the answer. **Applying to an image**
//! ([`RedoPlan::apply_to_image`]) is what the background materializer
//! does to a base image when it materializes, and what a read does to a
//! copy when it serves as of an LSN — never what ingest does.

use cascade_page::{is_initialized, parse_cell, PageView, SLOTS_BASE};
use cascade_redo::{apply_record, ApplyOutcome, RedoError, SegmentFill};
use cascade_storage_api::{CorruptionSite, PageKey, StoreError};

/// The routing cursor's answer: the open page, its base image, its
/// pending chain's fill lengths — one consistent read (see
/// [`PageSet::routing_cursor`]).
pub type RoutingCursor = (
    Option<PageNo>,
    Option<PageData>,
    Vec<usize>,
);
use cascade_types::{LocalBoxFuture, Lsn, PageNo, PAGE_SIZE, ScopeId, SegmentId};
use cascade_wal_format::WalRecord;

/// One page as the plan sees it: the image, and its page LSN — the END LSN
/// of the last record applied to it (S17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageData {
    /// Exactly `PAGE_SIZE` bytes.
    pub image: Vec<u8>,
    pub page_lsn: Lsn,
}

impl PageData {
    /// A never-written page: zeros, page LSN 0 (§4.5 promise 4).
    pub fn zero() -> Self {
        PageData {
            image: vec![0u8; PAGE_SIZE],
            page_lsn: Lsn(0),
        }
    }
}

/// The store's page set for one scope, as offered to a plan. Every method
/// copies the page out and back: nothing borrows into the store across an
/// `await`, and the store's state lock is never held while a plan is
/// running.
///
/// A route runs under the scope's ingest gate, so it is the only router:
/// the answer cannot interleave with another ingester's.
pub trait PageSet {
    /// The scope whose pages these are.
    fn scope(&self) -> ScopeId;

    /// The segment's routing cursor in ONE consistent read: the open page
    /// (the highest the store holds, in memory or on disk), that page's
    /// BASE image, and its pending chain's fill lengths in order. One
    /// read, because a flush's publish folds the chain prefix into the
    /// base ATOMICALLY — a cursor assembled from split reads could
    /// double-count the fold (stale pending over a fresh base) or
    /// under-count it (fresh pending over a stale base), and both are
    /// mis-routes: onto a full page (SpillRequired at materialize) or
    /// onto a fresh one while the open page had room (the quiet kind).
    /// The base comes from the cache OR the disk — a materialized page
    /// whose base was evicted must still count its on-disk fill.
    fn routing_cursor<'a>(
        &'a self,
        segment: SegmentId,
    ) -> LocalBoxFuture<'a, Result<RoutingCursor, StoreError>>;
}

/// Where a routed record will land: the page whose chain receives it,
/// and the record's fill length (the bytes the page's free space must
/// cover once the chain applies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub page: PageKey,
    pub fill_len: usize,
}

/// What a log record does to a scope's pages. Implemented over
/// `cascade-redo`; a test shape lives in the conformance test.
///
/// The contract, which every plan must keep:
///
/// * `route` names the page whose chain receives the record, without
///   applying anything. A page-neutral record routes to `None` and only
///   advances the scope's ingested LSN (§6.2).
/// * `apply_to_image` applies ONE record to ONE image, idempotently by
///   LSN (§12.4: a record whose start is below the page LSN is already
///   in it and does nothing). A malformed record is an error, never a
///   silent skip.
/// * Records are handed over in LSN order, each exactly once.
pub trait RedoPlan: Send + Sync {
    /// `None` for a page-neutral record (it only advances the scope's
    /// ingested LSN, §6.2); `Some(route)` for a record whose changes
    /// land on `route.page`'s chain.
    fn route<'a>(
        &'a self,
        pages: &'a dyn PageSet,
        rec: &'a WalRecord,
        start: Lsn,
    ) -> LocalBoxFuture<'a, Result<Option<Route>, StoreError>>;

    /// Applies ONE record to ONE image, idempotently by LSN (S17).
    /// `scope`/`page` name the image for the error, nothing more.
    fn apply_to_image(
        &self,
        page: &mut PageData,
        rec: &WalRecord,
        start: Lsn,
        scope: ScopeId,
        page_key: PageKey,
    ) -> Result<(), StoreError>;
}

/// The heap-insert family (§12.4) over `cascade-redo`: WAL type 5
/// (`HeapInsert`) appended to its segment's pages under the sequential-fill
/// rule, and since the heap-dml slice the heap DML family (types 10–14)
/// routed BY NAME to the page each record names. Transaction markers, the
/// closed-timestamp heartbeat and the HLC high-water record are
/// page-neutral and inert here. Everything else — `LegacyInsert`, a row
/// image from before the page format, and the reserved bulk-load and
/// unlogged-marker families — is a record this plan cannot apply and is
/// not known to touch no page, and is refused rather than skipped.
///
/// **Where routing resumes.** The record names a segment, not a page, so
/// the plan asks the store for the segment's highest page and reads that
/// page's header as the fill cursor's base. The cursor is therefore
/// derived from what the store actually holds — the base image's header
/// PLUS the pending chain's fill lengths (§6.2: the chain holds records
/// the disk has not seen) — never kept as state beside them, which is
/// what makes it right after a restart: chains rebuilt by re-ingest fold
/// over the same base header the disk carries.
///
/// The open page is read through `cascade-page`'s full validation, not a
/// header-only peek. A damaged `free_offset` would otherwise route every
/// later insert to a fresh page — a quiet mis-route — where it must refuse.
pub struct HeapInsertRedo;

impl HeapInsertRedo {
    pub const fn new() -> Self {
        HeapInsertRedo
    }
}

impl Default for HeapInsertRedo {
    fn default() -> Self {
        HeapInsertRedo
    }
}

fn image_of(page: &PageData) -> &[u8; PAGE_SIZE] {
    page.image
        .as_slice()
        .try_into()
        .expect("a page image is PAGE_SIZE bytes")
}

/// Names the law a redo refusal broke, in the contract's own errors.
fn redo_error(e: RedoError, scope: ScopeId, at: Lsn, page: PageKey) -> StoreError {
    match e {
        // The record passed its CRC but does not hold a page-format cell:
        // only a buggy encoder produces that, and it is damage at `at`.
        // The same for a record that contradicts itself (the HEAP_ONLY
        // cross-page relink): damage at its own LSN, ingest stops there.
        RedoError::CorruptCell
        | RedoError::Unplaceable(_)
        | RedoError::SelfContradiction(_) => StoreError::Corruption {
            what: CorruptionSite::LogFrame { scope, at },
        },
        RedoError::Page(_) => StoreError::Corruption {
            what: CorruptionSite::Page { scope, page },
        },
        RedoError::UnsupportedRecord(what) => StoreError::Unsupported(what),
    }
}

impl RedoPlan for HeapInsertRedo {
    fn route<'a>(
        &'a self,
        pages: &'a dyn PageSet,
        rec: &'a WalRecord,
        start: Lsn,
    ) -> LocalBoxFuture<'a, Result<Option<Route>, StoreError>> {
        Box::pin(async move {
            let scope = pages.scope();
            let (segment, cell) = match rec {
                WalRecord::HeapInsert { segment, cell, .. } => {
                    // Ingest validates what it chains: a record whose cell
                    // is malformed must stop ingest AT ITS LSN (the plan
                    // contract's "malformed is an error, never a silent
                    // skip") — the materializer would only find it later.
                    // The damaged thing is the LOG RECORD at `start`, and
                    // that is how it is named.
                    if parse_cell(cell).is_err() {
                        return Err(StoreError::Corruption {
                            what: CorruptionSite::LogFrame { scope, at: start },
                        });
                    }
                    (segment, cell)
                }
                // A pre-page-format row image is a page change this plan
                // cannot apply. Treating it as inert would let the manifest
                // advance past a row that was never materialized, so it is
                // refused: the runtime replays those logs, the page store
                // does not.
                WalRecord::LegacyInsert { .. } => {
                    return Err(StoreError::Unsupported(
                        "LegacyInsert has no page redo: its logs are replayed by the runtime, not the page store",
                    ))
                }
                // Page-neutral by nature: transaction markers and the
                // scope-wide housekeeping records.
                WalRecord::BeginTxn { .. }
                | WalRecord::CommitTxn { .. }
                | WalRecord::AbortTxn { .. }
                | WalRecord::ClosedTsHeartbeat { .. }
                | WalRecord::HlcHighWater { .. } => return Ok(None),
                // Reserved families that are not page-neutral by nature —
                // a bulk load puts data on pages — and whose payload shapes
                // do not exist yet. Skipped, they would let the manifest
                // advance past a page change that was never applied.
                WalRecord::BulkLoad | WalRecord::UnloggedMarker => {
                    return Err(StoreError::Unsupported(
                        "a reserved record family (bulk load, unlogged marker) has no page apply yet",
                    ))
                }
                // The heap DML family (types 10-14) routes BY NAME (D2):
                // the record names its (segment, page_no) and replay takes
                // placement from the record — no cursor. Type 5's
                // sequential-fill cursor keeps serving type 5 only; the
                // two rules never consult each other.
                //
                // Fill lengths (D2/section 8): record 10 costs the cell's
                // bytes (it consumes tail space when the slot is new);
                // 11-14 cost zero. The fill cursor folds these only for a
                // later type-5 insert, which cannot follow the switch
                // (D7) — the folding law is unchanged, never exercised
                // across the boundary.
                //
                // The same ingest-validation law as type 5: a malformed
                // cell stops ingest AT ITS LSN — the materializer would
                // only find it later.
                WalRecord::HeapInsertV2 {
                    segment,
                    page_no,
                    cell,
                    ..
                } => {
                    if parse_cell(cell).is_err() {
                        return Err(StoreError::Corruption {
                            what: CorruptionSite::LogFrame { scope, at: start },
                        });
                    }
                    return Ok(Some(Route {
                        page: PageKey {
                            segment: *segment,
                            page_no: *page_no,
                        },
                        fill_len: cell.len(),
                    }));
                }
                WalRecord::HeapStampDeleter {
                    segment, page_no, ..
                }
                | WalRecord::HeapRelink {
                    segment, page_no, ..
                }
                | WalRecord::HeapPrune {
                    segment, page_no, ..
                }
                | WalRecord::HeapSlotFree {
                    segment, page_no, ..
                } => {
                    return Ok(Some(Route {
                        page: PageKey {
                            segment: *segment,
                            page_no: *page_no,
                        },
                        fill_len: 0,
                    }));
                }
            };
            // The ATOMIC cursor (see `PageSet::routing_cursor`): open
            // page, base, pending fill lengths — one read, so a flush's
            // publish cannot fold the prefix into the base between the
            // cursor's halves.
            let (high, open_base, pending) = pages.routing_cursor(*segment).await?;
            let page_no = match high {
                None => 0,
                Some(high) => {
                    let open_key = PageKey {
                        segment: *segment,
                        page_no: high,
                    };
                    // A base-less or never-written open page is one whose
                    // every record is still pending: its base is the ZERO
                    // page — a fresh page's fill starts at the slot array
                    // with no slots — and the fold below carries its whole
                    // fill. An initialized base parses through
                    // `cascade-page`'s full validation (header bounds and
                    // every cell): a damaged `free_offset` would otherwise
                    // route every later insert to a fresh page — a quiet
                    // mis-route — where it must refuse.
                    let open = open_base.unwrap_or_else(PageData::zero);
                    let fresh = !is_initialized(image_of(&open));
                    let (slot_count, free_offset) = if fresh {
                        // A never-written page's fill state is the same
                        // `SegmentFill::start()` names: cells grow DOWN
                        // from the end of the page, so the fresh
                        // free_offset is the page size itself.
                        (0u16, PAGE_SIZE as u16)
                    } else {
                        let view = PageView::parse(image_of(&open))
                            .map_err(|e| redo_error(RedoError::Page(e), scope, start, open_key))?;
                        (
                            view.slot_count() as u16,
                            (SLOTS_BASE + 2 * view.slot_count() + view.free_bytes()) as u16,
                        )
                    };
                    // The pure question, over the base header PLUS the
                    // pending chain (§6.2: the chain holds records the disk
                    // has not seen — the cursor folds them in).
                    let mut fill =
                        SegmentFill::from_page_header(high, slot_count, free_offset);
                    for len in &pending {
                        // Every pending entry was routed here when it fit;
                        // a spill in the fold means the base and the chain
                        // disagree, which no correct store produces.
                        if fill.route(*len).is_err() {
                            return Err(StoreError::Unsupported(
                                "sequential fill: the pending chain disagrees with the base header",
                            ));
                        }
                    }
                    fill.would_route(cell.len())
                        .map_err(|e| redo_error(e, scope, start, open_key))?
                }
            };
            Ok(Some(Route {
                page: PageKey {
                    segment: *segment,
                    page_no,
                },
                fill_len: cell.len(),
            }))
        })
    }

    fn apply_to_image(
        &self,
        page: &mut PageData,
        rec: &WalRecord,
        start: Lsn,
        scope: ScopeId,
        key: PageKey,
    ) -> Result<(), StoreError> {
        // The image-level apply. A record the plan refuses (LegacyInsert,
        // the reserved families) never reached a chain — routing refuses
        // it first — so reaching here with one is a store bug, and a
        // page-neutral record is `NotAPageRecord`'s no-op.
        match apply_record(image_mut_of(page), rec, start)
            .map_err(|e| redo_error(e, scope, start, key))?
        {
            ApplyOutcome::Applied { end } => {
                page.page_lsn = end;
                Ok(())
            }
            // Already in the image (S17). The materializer re-applies
            // chains the doublewrite may have already persisted, and a
            // read's chain slice is filtered by LSN before applying —
            // a skip here is the idempotence law doing its job.
            ApplyOutcome::Skipped => Ok(()),
            ApplyOutcome::NotAPageRecord => Ok(()),
            // The chain said this record was routed here and the page
            // said it has no room: the two disagree, which no correct
            // store produces. Loud, never a guess.
            ApplyOutcome::SpillRequired => Err(StoreError::Unsupported(
                "sequential fill: the chain and the image disagree on free space",
            )),
        }
    }
}

fn image_mut_of(page: &mut PageData) -> &mut [u8; PAGE_SIZE] {
    page.image
        .as_mut_slice()
        .try_into()
        .expect("a page image is PAGE_SIZE bytes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_page::encode_cell;
    use cascade_types::{TxnId, VersionWord};
    use cascade_wal_format::encoded_len;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// An in-memory `PageSet` — just enough store for the plan's tests.
    /// `pending` mirrors the store's chains: a routed record's fill
    /// length, keyed by the page its route named.
    /// A pending chain entry, as the store holds it: routed, not applied.
    #[derive(Clone)]
    struct Pend {
        start: Lsn,
        fill_len: usize,
        rec: WalRecord,
    }

    struct MemPages {
        scope: ScopeId,
        pages: Mutex<HashMap<PageKey, PageData>>,
        high: Mutex<HashMap<SegmentId, PageNo>>,
        pending: Mutex<HashMap<PageKey, Vec<Pend>>>,
    }

    impl MemPages {
        fn new() -> Self {
            MemPages {
                scope: ScopeId(1),
                pages: Mutex::new(HashMap::new()),
                high: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
            }
        }

        fn snapshot(&self) -> HashMap<PageKey, PageData> {
            self.pages.lock().unwrap().clone()
        }

        /// The ingest half, as the store does it: route, then chain.
        async fn ingest(&mut self, rec: &WalRecord, start: Lsn) -> Route {
            let r = HeapInsertRedo::new()
                .route(self, rec, start)
                .await
                .expect("routes")
                .expect("a page-touching record");
            if r.fill_len > 0 {
                self.pending
                    .lock()
                    .unwrap()
                    .entry(r.page)
                    .or_default()
                    .push(Pend {
                        start,
                        fill_len: r.fill_len,
                        rec: rec.clone(),
                    });
                self.high
                    .lock()
                    .unwrap()
                    .entry(r.page.segment)
                    .and_modify(|h| *h = (*h).max(r.page.page_no))
                    .or_insert(r.page.page_no);
            }
            r
        }

        /// The materializer half: base + apply the chain, clear it — the
        /// store's `snapshot` in miniature.
        fn materialize(&mut self, key: PageKey) {
            let recs = self.pending.lock().unwrap().remove(&key).unwrap_or_default();
            let plan = HeapInsertRedo::new();
            let mut page = match self.get_sync(key) {
                Some(p) => p,
                None => PageData::zero(),
            };
            for e in &recs {
                plan.apply_to_image(&mut page, &e.rec, e.start, self.scope, key)
                    .expect("applies");
            }
            self.put_page(key, page);
        }

        fn get_sync(&self, key: PageKey) -> Option<PageData> {
            self.pages.lock().unwrap().get(&key).cloned()
        }
    }

    impl MemPages {
        fn high_page(&self, segment: SegmentId) -> Option<PageNo> {
            self.high.lock().unwrap().get(&segment).copied()
        }

        fn pending_cell_lens(&self, page: PageKey) -> Vec<usize> {
            self.pending
                .lock()
                .unwrap()
                .get(&page)
                .map(|c| c.iter().map(|e| e.fill_len).collect())
                .unwrap_or_default()
        }
    }

    impl PageSet for MemPages {
        fn scope(&self) -> ScopeId {
            self.scope
        }

        /// ONE lock hold — the same atomicity the store's cursor read has.
        fn routing_cursor<'a>(
            &'a self,
            segment: SegmentId,
        ) -> LocalBoxFuture<'a, Result<(Option<PageNo>, Option<PageData>, Vec<usize>), StoreError>>
        {
            Box::pin(async move {
                let high = self.high_page(segment);
                match high {
                    None => Ok((None, None, Vec::new())),
                    Some(high) => {
                        let key = PageKey {
                            segment,
                            page_no: high,
                        };
                        Ok((
                            Some(high),
                            self.pages.lock().unwrap().get(&key).cloned(),
                            self.pending_cell_lens(key),
                        ))
                    }
                }
            })
        }
    }

    fn insert(xid: u64, segment: u32, payload: &[u8]) -> WalRecord {
        WalRecord::HeapInsert {
            xid,
            segment: SegmentId(segment),
            cell: encode_cell(VersionWord::uncommitted(TxnId(xid)), payload).expect("fits"),
        }
    }

    fn page(segment: u32, page_no: u32) -> PageKey {
        PageKey {
            segment: SegmentId(segment),
            page_no,
        }
    }

    /// A 3000-byte payload is a 3026-byte cell plus its 2-byte slot; two
    /// fill an 8160-byte page (6056 used) and a third does not (9084).
    const PER_PAGE: usize = 2;

    #[test]
    fn sequential_fill_routes_whole_cells_across_pages() {
        futures_lite::future::block_on(async {
            let mut pages = MemPages::new();
            let mut at = Lsn(0);
            let mut routes = Vec::new();
            for i in 0..7u64 {
                let rec = insert(i, 1, &[b'x'; 3000]);
                routes.push(pages.ingest(&rec, at).await);
                at = Lsn(at.0 + encoded_len(&rec) as u64);
            }
            assert_eq!(pages.high_page(SegmentId(1)), Some(3), "pages 0..=3");
            for (i, r) in routes.iter().enumerate() {
                assert_eq!(r.page, page(1, (i / PER_PAGE) as u32), "route {i}");
                assert_eq!(r.fill_len, 3026, "the cell length is the fill length");
            }
            // A different segment fills from its own page 0.
            let rec = insert(9, 2, b"other");
            let r = pages.ingest(&rec, at).await;
            assert_eq!(r.page, page(2, 0));
            assert_eq!(pages.high_page(SegmentId(2)), Some(0));
            assert_eq!(pages.high_page(SegmentId(1)), Some(3), "segment 1 untouched");
        });
    }

    #[test]
    fn page_neutral_records_route_to_none() {
        futures_lite::future::block_on(async {
            let pages = MemPages::new();
            let plan = HeapInsertRedo::new();
            for rec in [
                WalRecord::BeginTxn { xid: 1 },
                WalRecord::CommitTxn {
                    xid: 1,
                    commit_ts: cascade_types::Hlc(1),
                },
                WalRecord::AbortTxn { xid: 1 },
                WalRecord::ClosedTsHeartbeat { closed_ts: 1 },
                WalRecord::HlcHighWater { max_issued: 1 },
            ] {
                assert!(
                    matches!(plan.route(&pages, &rec, Lsn(0)).await, Ok(None)),
                    "{rec:?}"
                );
            }
            assert!(pages.snapshot().is_empty());
            assert!(pages.high.lock().unwrap().is_empty());
        });
    }

    /// A bulk load puts data on pages. A plan that reported it as touching
    /// nothing would let the store's manifest advance past a page change
    /// that was never applied, so it is refused until its apply exists.
    #[test]
    fn reserved_page_families_are_refused_not_inert() {
        futures_lite::future::block_on(async {
            let pages = MemPages::new();
            let plan = HeapInsertRedo::new();
            for rec in [WalRecord::BulkLoad, WalRecord::UnloggedMarker] {
                assert!(
                    matches!(
                        plan.route(&pages, &rec, Lsn(0)).await,
                        Err(StoreError::Unsupported(_))
                    ),
                    "{rec:?}"
                );
            }
            assert!(pages.snapshot().is_empty());
        });
    }

    /// The pending chain IS the cursor's delta: with records chained but
    /// not yet materialized, the route folds their fill lengths over the
    /// base header — the third record routes to the NEXT page even though
    /// the base header still looks empty.
    #[test]
    fn the_route_folds_the_pending_chain_over_the_base_header() {
        futures_lite::future::block_on(async {
            let mut pages = MemPages::new();
            let mut at = Lsn(0);
            for i in 0..2u64 {
                let rec = insert(i, 1, &[b'x'; 3000]);
                pages.ingest(&rec, at).await;
                at = Lsn(at.0 + encoded_len(&rec) as u64);
            }
            // The base image is still zeros (nothing materialized); the
            // pending chain holds two full cells. The next route must
            // spill to page 1.
            let rec = insert(9, 1, &[b'x'; 3000]);
            let r = pages.ingest(&rec, at).await;
            assert_eq!(r.page, page(1, 1), "the fold saw the pending fills");
        });
    }

    /// The resume law at the plan level: a restarted store holds the
    /// MATERIALIZED prefix of each page and re-ingests the rest — and its
    /// routes land exactly where an uninterrupted run's did.
    #[test]
    fn routing_resumes_from_the_open_page_alone() {
        futures_lite::future::block_on(async {
            let record = insert(1, 1, &[b'y'; 3000]);
            let len = encoded_len(&record) as u64;

            // Uninterrupted: five records, two to a page, over pages 0..=2,
            // the first page materialized along the way.
            let mut whole = MemPages::new();
            let mut at = Lsn(0);
            for i in 0..5u64 {
                whole.ingest(&record, at).await;
                at = Lsn(at.0 + len);
                if i == PER_PAGE as u64 - 1 {
                    whole.materialize(page(1, 0));
                }
            }
            for p in [1u32, 2] {
                whole.materialize(page(1, p));
            }
            // Resumed: the store holds ONLY the materialized base of
            // page 0; everything since is re-ingested over it.
            let mut resumed = MemPages::new();
            let restored = whole.snapshot()[&page(1, 0)].clone();
            resumed.put_page(page(1, 0), restored);
            let mut at = Lsn((PER_PAGE as u64) * len);
            for i in PER_PAGE..5 {
                let r = resumed.ingest(&record, at).await;
                assert_eq!(
                    r.page,
                    page(1, (i / PER_PAGE) as u32),
                    "the resumed fill lands where the uninterrupted one did"
                );
                at = Lsn(at.0 + len);
            }
            assert_eq!(resumed.high_page(SegmentId(1)), whole.high_page(SegmentId(1)));
            // Materializing each resumed chain reproduces the pages the
            // uninterrupted run holds.
            for p in [1u32, 2] {
                resumed.materialize(page(1, p));
            }
            for p in [0u32, 1, 2] {
                let a = resumed.snapshot()[&page(1, p)].clone();
                let b = whole.snapshot()[&page(1, p)].clone();
                if a != b {
                    let diff = a.image.iter().zip(b.image.iter()).position(|(x, y)| x != y);
                    eprintln!(
                        "DEBUG p={p} diff at {diff:?}: resumed lsn={:?} whole lsn={:?}",
                        a.page_lsn, b.page_lsn
                    );
                }
                assert_eq!(a, b, "page {p}: resumed == uninterrupted");
            }
        });
    }

    impl MemPages {
        fn put_page(&self, key: PageKey, page: PageData) {
            if page.page_lsn.0 > 0 {
                self.high
                    .lock()
                    .unwrap()
                    .entry(key.segment)
                    .and_modify(|h| *h = (*h).max(key.page_no))
                    .or_insert(key.page_no);
            }
            self.pages.lock().unwrap().insert(key, page);
        }
    }

    /// A structurally damaged open page is refused as page corruption,
    /// naming the page. A header-only read would miss this: the version and
    /// kind are intact, only `free_offset` is impossible. (The base here is
    /// a MATERIALIZED image: valid, then damaged — exactly what recovery
    /// can leave behind on a disk that lied about a sync.)
    #[test]
    fn a_damaged_open_page_refuses_naming_the_page() {
        futures_lite::future::block_on(async {
            let pages = MemPages::new();
            let plan = HeapInsertRedo::new();
            let mut base = PageData::zero();
            let first = insert(1, 1, b"row");
            plan.apply_to_image(&mut base, &first, Lsn(0), ScopeId(1), page(1, 0))
                .expect("initializes the base");
            // Damage: free_offset below the slot array — the version and
            // kind are intact, so a header-only peek would miss it.
            let img: &mut [u8; PAGE_SIZE] = base
                .image
                .as_mut_slice()
                .try_into()
                .expect("page-sized");
            img[6..8].copy_from_slice(&0u16.to_le_bytes());
            pages.put_page(page(1, 0), base);

            let next = insert(2, 1, b"next row");
            let err = plan.route(&pages, &next, Lsn(500)).await;
            assert!(
                matches!(
                    err,
                    Err(StoreError::Corruption {
                        what: CorruptionSite::Page {
                            scope: ScopeId(1),
                            page: damaged_key,
                        }
                    }) if damaged_key == page(1, 0)
                ),
                "got {err:?}"
            );
            assert!(
                pages.pending.lock().unwrap().is_empty(),
                "no chain entry was mis-routed into"
            );
        });
    }

    /// `apply_to_image` is idempotent by LSN: a record whose start is
    /// below the image's page LSN does nothing (S17 — the materializer
    /// re-applies chains a doublewrite may have already persisted).
    #[test]
    fn apply_to_image_skips_a_record_below_the_page_lsn() {
        let mut image = PageData::zero();
        let rec = insert(1, 1, b"row");
        HeapInsertRedo::new()
            .apply_to_image(&mut image, &rec, Lsn(100), ScopeId(1), page(1, 0))
            .expect("applies");
        assert_eq!(image.page_lsn, Lsn(100 + encoded_len(&rec) as u64));
        let before = image.clone();
        HeapInsertRedo::new()
            .apply_to_image(&mut image, &rec, Lsn(100), ScopeId(1), page(1, 0))
            .expect("skips");
        assert_eq!(image, before, "unchanged");
    }

    /// A malformed cell is refused, naming the log position — never a
    /// silent skip: the chain would carry a record the materializer
    /// cannot apply.
    #[test]
    fn a_malformed_cell_refuses_at_apply() {
        let mut rec = insert(1, 1, b"row");
        if let WalRecord::HeapInsert { cell, .. } = &mut rec {
            cell[..2].copy_from_slice(&3u16.to_le_bytes()); // the length prefix lies
        }
        let mut image = PageData::zero();
        let err =
            HeapInsertRedo::new()
                .apply_to_image(&mut image, &rec, Lsn(0), ScopeId(1), page(1, 0));
        assert!(
            matches!(
                err,
                Err(StoreError::Corruption {
                    what: CorruptionSite::LogFrame { scope: ScopeId(1), at: Lsn(0) }
                })
            ),
            "got {err:?}"
        );
        assert_eq!(image, PageData::zero(), "no change landed");
    }

    /// A legacy insert is unsupported — at ROUTE time (it never reaches a
    /// chain, so there is nothing to apply).
    #[test]
    fn a_legacy_insert_is_unsupported_not_skipped() {
        futures_lite::future::block_on(async {
            let pages = MemPages::new();
            let rec = WalRecord::LegacyInsert {
                xid: 1,
                table: SegmentId(1),
                id: 2,
                val: "v".into(),
            };
            assert!(matches!(
                HeapInsertRedo::new().route(&pages, &rec, Lsn(0)).await,
                Err(StoreError::Unsupported(_))
            ));
            assert!(pages.snapshot().is_empty());
        });
    }
}
