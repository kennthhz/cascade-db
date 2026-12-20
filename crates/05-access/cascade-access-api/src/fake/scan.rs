//! The fake engine's scan (design §8.7): a snapshot of the version list
//! taken at the first `next`, filtered row by row through visibility — so a
//! scan never sees a version created after it started (such versions carry a
//! later sub-id or commit timestamp, which visibility resolves). The scan
//! owns its `ReadView`, so the executor can write through the context while
//! it is alive (C15); S9.7 exercises that.

use std::sync::Arc;

use super::table::{FakeInner, LocatorFlavour};
use crate::error::TamError;
use crate::ids::IndexId;
use crate::keys::encode_key;
use crate::row::Projection;
use cascade_pgtypes::KeyRange;
use crate::scan::{Direction, IndexScanOpts, ScanRow, SeqScanOpts};
use cascade_txn_api::RowVisibility;
use cascade_pgtypes::KeyBytes;
use cascade_txn_api::ReadView;
use cascade_types::{OpCtx, PageKind};

/// One scan over the fake table.
pub struct FakeScan {
    inner: Arc<FakeInner>,
    view: ReadView,
    proj: Projection,
    /// Index-scan bindings: the index and its key range.
    index: Option<(IndexId, KeyRange)>,
    dir: Direction,
    /// Scan order: version indices, built at the first `next`.
    order: Vec<usize>,
    started: bool,
    pos: usize,
    /// Mark/restore position (supported when the flavour's caps allow).
    marked: Option<usize>,
    done: bool,
    /// The scan was constructed over an unknown index: the first `next`
    /// errors (F11).
    unknown_index: bool,
}

impl FakeScan {
    pub(super) fn new_seq(
        inner: Arc<FakeInner>,
        view: ReadView,
        proj: Projection,
        opts: SeqScanOpts,
    ) -> Self {
        FakeScan {
            inner,
            view,
            proj,
            index: None,
            dir: opts.dir,
            order: Vec::new(),
            started: false,
            pos: 0,
            marked: None,
            done: false,
            unknown_index: false,
        }
    }

    pub(super) fn new_index(
        inner: Arc<FakeInner>,
        view: ReadView,
        proj: Projection,
        index: IndexId,
        range: KeyRange,
        opts: IndexScanOpts,
        unknown_index: bool,
    ) -> Self {
        FakeScan {
            inner,
            view,
            proj,
            index: Some((index, range)),
            dir: opts.dir,
            order: Vec::new(),
            started: false,
            pos: 0,
            marked: None,
            done: false,
            unknown_index,
        }
    }

    /// Builds the scan order at the first `next` (design §8.7): heap
    /// flavour in version-id order (insertion order), IOT in primary-key
    /// order; an index scan in entry-key order filtered by its range.
    fn build_order(&mut self) {
        let st = self.inner.state.lock().expect("fake lock");
        let mut entries: Vec<(Option<KeyBytes>, usize)> = Vec::new();
        if super::table::truncation_hides(&st, &self.view) {
            self.order = Vec::new();
            self.started = true;
            self.pos = 0;
            self.done = false;
            return;
        }
        for (i, v) in st.versions.iter().enumerate() {
            if v.dead {
                continue;
            }
            if let Some((idx_id, range)) = &self.index {
                let Some(def) = st.indexes.iter().find(|d| d.id == *idx_id) else {
                    continue;
                };
                // Entry keys with nulls sort in (nulls never conflict, but a
                // scan range may still cover them; use the full encode).
                let Ok(key) = encode_key(&v.row, &def.key_columns) else {
                    continue;
                };
                let in_range = match (&range.lower, &range.upper) {
                    (std::ops::Bound::Included(lo), _) if key < *lo => false,
                    (std::ops::Bound::Excluded(lo), _) if key <= *lo => false,
                    (_, std::ops::Bound::Included(hi)) if key > *hi => false,
                    (_, std::ops::Bound::Excluded(hi)) if key >= *hi => false,
                    _ => true,
                };
                if in_range {
                    entries.push((Some(key), i));
                }
            } else {
                entries.push((v.pk.clone(), i));
            }
        }
        match (&self.index, self.dir) {
            (Some(_), Direction::Forward) | (Some(_), Direction::Backward) => {
                // Index scans order by entry key; backward reverses.
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                if self.dir == Direction::Backward {
                    entries.reverse();
                }
            }
            (None, Direction::Forward) => {
                // Seq scan: version-id order (heap) or pk order (IOT).
                if self.inner.flavour == LocatorFlavour::Iot {
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                }
            }
            (None, Direction::Backward) => {
                entries.sort_by_key(|e| std::cmp::Reverse(e.1));
            }
        }
        self.order = entries.into_iter().map(|(_, i)| i).collect();
        self.started = true;
        self.pos = 0;
        self.done = false;
    }

    fn locator_of(&self, id: usize) -> crate::locator::RowLocator {
        let st = self.inner.state.lock().expect("fake lock");
        match self.inner.flavour {
            LocatorFlavour::Heap => {
                use cascade_types::{DatabaseId, PageId, SegmentId};
                let rel = self.inner.desc.rel;
                crate::locator::RowLocator::Tid(crate::ids::Tid {
                    page: PageId {
                        db: DatabaseId(0),
                        segment: SegmentId(rel.0 as u32),
                        page_no: (id >> 16) as u32,
                        kind: PageKind::Data,
                    },
                    slot: (id & 0xFFFF) as u16,
                })
            }
            LocatorFlavour::Iot => crate::locator::RowLocator::Pk(
                st.versions[id].pk.clone().expect("iot version carries pk"),
            ),
        }
    }
}

impl crate::access::RowScan for FakeScan {
    async fn next(&mut self, _ctx: &OpCtx<'_>) -> Option<Result<ScanRow, TamError>> {
        if self.done {
            return None;
        }
        if self.unknown_index {
            self.done = true;
            return Some(Err(TamError::Unsupported("unknown index")));
        }
        if !self.started {
            self.build_order();
        }
        while self.pos < self.order.len() {
            let id = self.order[self.pos];
            self.pos += 1;
            // Row-by-row visibility filtering at yield time (§8.7).
            let verdict = {
                let st = self.inner.state.lock().expect("fake lock");
                let v = &st.versions[id];
                let deleter = if v.deleter.is_empty() || v.lock_only {
                    None
                } else {
                    Some(v.deleter)
                };
                self.view
                    .snapshot()
                    .row_visible(v.creator, deleter, self.view.services().status.as_ref())
            };
            match verdict {
                RowVisibility::Live => {
                    // The state guard must END before `locator_of` — it
                    // re-locks the same non-reentrant mutex.
                    let row = {
                        let st = self.inner.state.lock().expect("fake lock");
                        st.versions[id].row.project(&self.proj)
                    };
                    let loc = self.locator_of(id);
                    return Some(Ok(ScanRow { row, loc }));
                }
                RowVisibility::Deleted { .. } | RowVisibility::NotBornYet => continue,
            }
        }
        self.done = true;
        None
    }

    async fn rescan(&mut self, _ctx: &OpCtx<'_>, params: &crate::scan::ScanParams) -> Result<(), TamError> {
        // Re-bind at the SAME snapshot: only the index range changes (layer
        // §6.8). Construction does no work; neither does rescan (S9.1/S9.2).
        if let (Some((_, range)), Some(new)) = (self.index.as_mut(), params.range.as_ref()) {
            *range = new.clone();
        }
        self.started = false;
        self.done = false;
        self.pos = 0;
        self.marked = None;
        Ok(())
    }

    fn supports_mark_restore(&self) -> bool {
        self.inner.caps.mark_restore
    }

    fn mark(&mut self) {
        self.marked = Some(self.pos);
    }

    async fn restore(&mut self, _ctx: &OpCtx<'_>) -> Result<(), TamError> {
        if !self.inner.caps.mark_restore {
            return Err(TamError::Unsupported("mark/restore not supported"));
        }
        if let Some(m) = self.marked {
            self.pos = m;
            self.done = false;
        }
        Ok(())
    }

    async fn close(&mut self, _ctx: &OpCtx<'_>) {
        self.done = true;
    }
}
