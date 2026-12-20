//! The fake engine's [`TableAccess`] implementation (design §8.3–§8.5) and
//! its maintenance step (§8.6). Entry law on every call: `check_live`, then
//! the schema-version check for writes, then I/O injection — before anything
//! else.

use super::table::{
    status_word, ConflictOutcome, FakeTable,
};
use crate::access::{MaintenanceStep, TableAccess};
use crate::caps::{AmCapabilities, Budget, Progress, TableStats};
use crate::descriptor::IndexDef;
use crate::error::{FailCause, TamError};
use crate::ids::{IndexId, TableHandle};
use crate::keys::unique_probe_key;
use crate::locator::{index_key_lock, RowLocator};
use crate::outcome::{
    Conflict, Locked, RowLockMode, SpecToken, SpeculativeResult, WaitPolicy, WriteOutcome,
};
use crate::row::{ColumnSet, Projection, Row, RowRef};
use cascade_pgtypes::KeyRange;
use crate::scan::{IndexScanOpts, SeqScanOpts};
use cascade_txn_api::RowVisibility;
use cascade_pgtypes::KeyBytes;
use cascade_types::VersionWord;
use cascade_txn_api::{ReadView, TxnCtx};
use cascade_types::OpCtx;
use std::sync::Arc;

impl TableAccess for FakeTable {
    type Scan = super::scan::FakeScan;
    type Maint = super::table_impl::FakeMaint;

    fn handle(&self) -> TableHandle {
        FakeTable::handle(self)
    }

    fn capabilities(&self) -> &AmCapabilities {
        &self.inner.caps
    }

    fn stats(&self) -> TableStats {
        let mut st = self.inner.state.lock().expect("fake lock");
        st.stats.row_estimate = st.versions.len() as f64;
        st.stats
    }

    async fn insert(&self, _ctx: &OpCtx<'_>, txn: &mut TxnCtx, row: &Row) -> Result<WriteOutcome, TamError> {
        self.enter(txn, true)?;
        let max = self.inner.cfg.max_row_bytes;
        let size = FakeTable::row_size(row);
        if size > max {
            return Err(TamError::RowTooLarge { len: size, max });
        }
        // IOT: the primary key's unique check runs BEFORE the row step, as a
        // value (design §8.3 insert step 2).
        if self.inner.flavour == super::table::LocatorFlavour::Iot {
            if let Some(idx) = self.pkey_unique_index() {
                let k = unique_probe_key(row, &idx.key_columns)
                    .map_err(|_| TamError::Unsupported("NUL in a text key"))?;
                if let Some(k) = k {
                    if let Some(res) = self.unique_check(txn, &idx, &k, false, None).await? {
                        match res {
                            SpeculativeResult::UniqueViolation { index, key } => {
                                return Ok(WriteOutcome::UniqueViolation { index, key });
                            }
                            // A wait bound expiring BEFORE the row step is a
                            // value the executor decides on (design §8.3
                            // insert step 2) — never a panic.
                            SpeculativeResult::KeyBusy(Conflict::InProgress { holder }) => {
                                return Ok(WriteOutcome::Conflict(Conflict::InProgress { holder }));
                            }
                            other => unreachable!("pre-row check yields violation or busy, got {other:?}"),
                        }
                    }
                }
            }
        }
        let id = self.write_row(txn, None, row, false)?;
        self.post_row_unique_checks(txn, row, Some(id)).await?;
        let st = self.inner.state.lock().expect("fake lock");
        let locator = self.locator_of(&st, id);
        Ok(WriteOutcome::Done { locator })
    }

    async fn update(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        new: &Row,
        changed: &ColumnSet,
    ) -> Result<WriteOutcome, TamError> {
        self.enter(txn, true)?;
        let mode = self.update_mode(changed);
        let updates_key = self.updates_key(changed);
        match self.conflict_check(txn, loc, mode, WaitPolicy::Wait).await? {
            ConflictOutcome::NotVisible => Ok(WriteOutcome::NotVisible),
            ConflictOutcome::Conflict(c) => Ok(WriteOutcome::Conflict(c)),
            ConflictOutcome::Proceed { newest } => {
                // IOT with a primary-key change: the new key's unique check
                // runs BEFORE the write, as a value (design §8.3 update
                // step 2).
                if self.inner.flavour == super::table::LocatorFlavour::Iot
                    && updates_key
                {
                    if let Some(idx) = self.pkey_unique_index() {
                        let k = unique_probe_key(new, &idx.key_columns)
                            .map_err(|_| TamError::Unsupported("NUL in a text key"))?;
                        if let Some(k) = k {
                            if let Some(res) = self.unique_check(txn, &idx, &k, false, None).await? {
                                match res {
                                    SpeculativeResult::UniqueViolation { index, key } => {
                                        return Ok(WriteOutcome::UniqueViolation { index, key });
                                    }
                                    SpeculativeResult::KeyBusy(Conflict::InProgress { holder }) => {
                                        return Ok(WriteOutcome::Conflict(Conflict::InProgress { holder }));
                                    }
                                    other => unreachable!("pre-row check yields violation or busy, got {other:?}"),
                                }
                            }
                        }
                    }
                }
                let id = self.write_row(txn, Some(newest), new, updates_key)?;
                // Unique checks for each unique index whose columns are in
                // `changed` (design §8.3 update step 4): failures mark the
                // transaction failed (D-14). The new version is excluded
                // (it is the row itself).
                for idx in self.unique_indexes() {
                    if !idx.key_columns.iter().any(|c| changed.contains(*c)) {
                        continue;
                    }
                    let Some(k) = unique_probe_key(new, &idx.key_columns)
                        .map_err(|_| TamError::Unsupported("NUL in a text key"))?
                    else {
                        continue;
                    };
                    match self.unique_check(txn, &idx, &k, false, Some(id)).await? {
                        Some(SpeculativeResult::UniqueViolation { index, key }) => {
                            txn.mark_failed();
                            return Err(TamError::StatementFailed {
                                cause: FailCause::UniqueViolation { index, key },
                            });
                        }
                        Some(SpeculativeResult::KeyBusy(Conflict::InProgress { holder })) => {
                            txn.mark_failed();
                            return Err(TamError::StatementFailed {
                                cause: FailCause::WaitExpired { holder },
                            });
                        }
                        Some(_) | None => {}
                    }
                }
                let st = self.inner.state.lock().expect("fake lock");
                let locator = self.locator_of(&st, id);
                Ok(WriteOutcome::Done { locator })
            }
        }
    }

    async fn delete(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
    ) -> Result<WriteOutcome, TamError> {
        self.enter(txn, true)?;
        // Delete takes the strictest mode and always counts as a key update
        // (design §8.3 delete: as update steps 1 and 3 with updates_key).
        match self.conflict_check(txn, loc, RowLockMode::Update, WaitPolicy::Wait).await? {
            ConflictOutcome::NotVisible => Ok(WriteOutcome::NotVisible),
            ConflictOutcome::Conflict(c) => Ok(WriteOutcome::Conflict(c)),
            ConflictOutcome::Proceed { newest } => {
                self.stamp_deleter(txn, newest, /*updates_key*/ true, /*lock_only*/ false)?;
                let st = self.inner.state.lock().expect("fake lock");
                let locator = self.locator_of(&st, newest);
                Ok(WriteOutcome::Done { locator })
            }
        }
    }

    async fn lock_row(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        mode: RowLockMode,
        wait: WaitPolicy,
        proj: &Projection,
    ) -> Result<Locked, TamError> {
        self.enter(txn, true)?;
        loop {
            match self.conflict_check(txn, loc, mode, wait).await? {
                ConflictOutcome::NotVisible => {
                    return Ok(Locked { outcome: WriteOutcome::NotVisible, row: None })
                }
                ConflictOutcome::Conflict(c) => {
                    return Ok(Locked { outcome: WriteOutcome::Conflict(c), row: None })
                }
                ConflictOutcome::Proceed { newest } => match mode {
                    RowLockMode::Update | RowLockMode::NoKeyUpdate => {
                        // Stamp a lock-only deleter (W3's acquire rides
                        // `stamp_deleter` for our own earlier sub-ids).
                        self.stamp_deleter(
                            txn,
                            newest,
                            mode == RowLockMode::Update,
                            /*lock_only*/ true,
                        )?;
                        let row = {
                            let st = self.inner.state.lock().expect("fake lock");
                            let v = &st.versions[newest];
                            v.row.project(proj)
                        };
                        let st = self.inner.state.lock().expect("fake lock");
                        let locator = self.locator_of(&st, newest);
                        return Ok(Locked {
                            outcome: WriteOutcome::Done { locator },
                            row: Some(row),
                        });
                    }
                    RowLockMode::Share | RowLockMode::KeyShare => {
                        // Take the manager lock; a refusal means a holder
                        // appeared between the check and now — restart.
                        let key = {
                            let st = self.inner.state.lock().expect("fake lock");
                            self.locator_of(&st, newest).lock_key(self.inner.desc.rel)
                        };
                        let xid = txn.write_xid();
                        let locks = txn.services().locks.clone();
                        if locks.try_acquire(&key, xid, mode.to_txn()).is_err() {
                            continue;
                        }
                        let row = {
                            let st = self.inner.state.lock().expect("fake lock");
                            st.versions[newest].row.project(proj)
                        };
                        let st = self.inner.state.lock().expect("fake lock");
                        let locator = self.locator_of(&st, newest);
                        return Ok(Locked {
                            outcome: WriteOutcome::Done { locator },
                            row: Some(row),
                        });
                    }
                },
            }
        }
    }

    async fn insert_speculative(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        row: &Row,
        index: IndexId,
    ) -> Result<SpeculativeResult, TamError> {
        self.enter(txn, true)?;
        let max = self.inner.cfg.max_row_bytes;
        let size = FakeTable::row_size(row);
        if size > max {
            return Err(TamError::RowTooLarge { len: size, max });
        }
        let idx = self.index_by_id(index)?;
        // The arbitrating index's unique check runs BEFORE the row step, as
        // a value (design §8.3).
        let probe = unique_probe_key(row, &idx.key_columns)
            .map_err(|_| TamError::Unsupported("NUL in a text key"))?;
        if let Some(k) = &probe {
            if let Some(res) = self.unique_check(txn, &idx, k, /*arbitrating*/ true, None).await? {
                return Ok(res);
            }
        }
        let id = self.write_row(txn, None, row, false)?;
        let spec = txn.register_spec(self.inner.desc.rel.0);
        {
            let mut st = self.inner.state.lock().expect("fake lock");
            st.specs.insert(spec, id);
            // Remember the arbitrating key for abort's wake signal, keyed by
            // this spec's token.
            if let Some(k) = &probe {
                st.spec_keys.insert(spec, (index, k.clone()));
            }
        }
        Ok(SpeculativeResult::Installed(SpecToken::engine_new(self.inner.desc.rel, spec)))
    }

    async fn complete_speculative(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        t: SpecToken,
    ) -> Result<RowLocator, TamError> {
        self.enter(txn, false)?;
        let (id, arbitrating) = {
            let mut st = self.inner.state.lock().expect("fake lock");
            let id = st
                .specs
                .remove(&t.id())
                .ok_or(TamError::Unsupported("unknown speculative token"))?;
            // The key's holder ENDED (completed): wake any parked loser —
            // its re-check now finds the committed duplicate (N4).
            let arbitrating = st.spec_keys.remove(&t.id());
            (id, arbitrating)
        };
        txn.resolve_spec(t.rel().0, t.id());
        if let Some((index, key)) = arbitrating {
            txn.services().waits.signal(&crate::locator::index_key_lock(index, &key));
        }
        let st = self.inner.state.lock().expect("fake lock");
        Ok(self.locator_of(&st, id))
    }

    async fn abort_speculative(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        t: SpecToken,
    ) -> Result<(), TamError> {
        self.enter(txn, false)?;
        // One guard for both the spec removal and the key pop — take_spec_key
        // re-locks the same non-reentrant mutex (self-deadlock).
        let (id, index, key) = {
            let mut st = self.inner.state.lock().expect("fake lock");
            let id = st
                .specs
                .remove(&t.id())
                .ok_or(TamError::Unsupported("unknown speculative token"))?;
            let (index, key) = st
                .spec_keys
                .remove(&t.id())
                .unwrap_or((IndexId(0), KeyBytes(Vec::new())));
            (id, index, key)
        };
        // Stamp the deleter with the creator's own id: the create and delete
        // words then name the same in-progress transaction, which the unique
        // check ignores (design §8.3).
        {
            let mut st = self.inner.state.lock().expect("fake lock");
            let creator = st.versions[id].creator;
            st.versions[id].deleter = creator;
            st.versions[id].lock_only = false;
            st.versions[id].updates_key = false;
        }
        txn.record_stamp(StampPos::engine_new());
        txn.resolve_spec(t.rel().0, t.id());
        txn.services().waits.signal(&index_key_lock(index, &key));
        Ok(())
    }

    async fn fetch(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<RowRef>, TamError> {
        if let Err(l) = txn.check_live() {
            if let cascade_txn_api::Liveness::Fenced { .. } = l {
                txn.poison(cascade_txn_api::Poison::Fenced);
            }
            return Err(l.into());
        }
        let view = txn.read_view();
        let Some(id) = self.resolve_visible(&view, loc) else {
            return Ok(None);
        };
        let st = self.inner.state.lock().expect("fake lock");
        Ok(Some(st.versions[id].row.project(proj)))
    }

    async fn fetch_latest_committed(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        proj: &Projection,
    ) -> Result<Option<(RowLocator, RowRef)>, TamError> {
        if let Err(l) = txn.check_live() {
            if let cascade_txn_api::Liveness::Fenced { .. } = l {
                txn.poison(cascade_txn_api::Poison::Fenced);
            }
            return Err(l.into());
        }
        loop {
            {
                let st = self.inner.state.lock().expect("fake lock");
                if super::table::truncation_hides(&st, &txn.read_view()) {
                    return Ok(None); // the truncating txn sees an empty table
                }
            }
            let snap = txn.fresh_snapshot().await?;
            // The state pass is scoped: the mutex guard ends before any
            // await (the wait below, or the next loop's fresh snapshot).
            enum Latest {
                Found(RowLocator, RowRef),
                Gone,
                Wait(cascade_types::TxnId),
            }
            let decision = {
                let view = txn.read_view();
                let src = view.services().status.as_ref();
                let st = self.inner.state.lock().expect("fake lock");
                let Some(target) = self.resolve_index(&st, loc) else {
                    return Ok(None);
                };
                let newest = FakeTable::chain_end(&st, target, self.inner.flavour);
                // An in-flight holder of the newest version blocks the read:
                // wait, then start again (design §8.3).
                let word_holder = |w: VersionWord| -> Option<cascade_types::TxnId> {
                    if let TxnStatus::InProgress { top } = status_word(src, w) {
                        if Some(top) != txn.xid() {
                            return Some(top);
                        }
                    }
                    None
                };
                let v = &st.versions[newest];
                let holder = word_holder(v.creator).or_else(|| {
                    (!v.lock_only && !v.deleter.is_empty())
                        .then(|| word_holder(v.deleter))
                        .flatten()
                });
                if let Some(h) = holder {
                    Latest::Wait(h)
                } else {
                    // Walk newest→older: the first Live version is the latest
                    // committed state; a visible delete before any Live means
                    // the row is gone (S5.3).
                    let mut cur = Some(newest);
                    let mut out = Latest::Gone;
                    while let Some(i) = cur {
                        let v = &st.versions[i];
                        let deleter = if v.deleter.is_empty() || v.lock_only {
                            None
                        } else {
                            Some(v.deleter)
                        };
                        match snap.row_visible(v.creator, deleter, src) {
                            RowVisibility::Live => {
                                let row = v.row.project(proj);
                                out = Latest::Found(self.locator_of(&st, i), row);
                                break;
                            }
                            RowVisibility::Deleted { .. } => {
                                out = Latest::Gone;
                                break;
                            }
                            RowVisibility::NotBornYet => cur = FakeTable::older(&st, i, self.inner.flavour),
                        }
                    }
                    out
                }
            };
            match decision {
                Latest::Found(locator, row) => return Ok(Some((locator, row))),
                Latest::Gone => return Ok(None),
                Latest::Wait(h) => {
                    // A read-only transaction may need to wait out an
                    // in-flight writer: allocate its id now (the wait seam
                    // is keyed on transaction ids).
                    txn.write_xid();
                    FakeTable::wait_for(txn, super::table::WaitTarget::Txn(h)).await?;
                    continue;
                }
            }
        }
    }

    fn seq_scan(&self, view: &ReadView, proj: &Projection, opts: SeqScanOpts) -> Self::Scan {
        super::scan::FakeScan::new_seq(Arc::clone(&self.inner), view.clone(), proj.clone(), opts)
    }

    fn index_scan(
        &self,
        view: &ReadView,
        index: IndexId,
        range: KeyRange,
        proj: &Projection,
        opts: IndexScanOpts,
    ) -> Self::Scan {
        // An unknown index errors at the scan's first `next` (the trait's
        // scan constructor is infallible).
        let known = self.inner.state.lock().expect("fake lock").indexes.iter().any(|i| i.id == index);
        super::scan::FakeScan::new_index(
            Arc::clone(&self.inner),
            view.clone(),
            proj.clone(),
            index,
            range,
            opts,
            !known,
        )
    }

    async fn build_index(
        &self,
        _ctx: &OpCtx<'_>,
        txn: &mut TxnCtx,
        def: &IndexDef,
    ) -> Result<(), TamError> {
        self.enter(txn, true)?;
        {
            let mut st = self.inner.state.lock().expect("fake lock");
            if st.indexes.iter().any(|i| i.id == def.id) {
                return Err(TamError::Unsupported("index already exists"));
            }
            st.indexes.push(def.clone());
            // The truncating txn builds over an EMPTY table (no versions to
            // check).
            if super::table::truncation_hides(&st, &txn.read_view()) {
                return Ok(());
            }
        }
        if def.unique {
            // The unique check over all current versions, through the
            // §11.4 truth table (visibility + own-delete + spec-abort rules
            // — a naive raw count would fail any updated table, round-2
            // N3): every COMMITTED version's key goes through unique_check;
            // two distinct committed rows on one key violate.
            let view = txn.read_view();
            let st = self.inner.state.lock().expect("fake lock");
            let mut committed_keys: Vec<(KeyBytes, ())> = Vec::new();
            for v in st.versions.iter() {
                if v.dead {
                    continue;
                }
                let Some(k) = unique_probe_key(&v.row, &def.key_columns)
                    .map_err(|_| TamError::Unsupported("NUL in a text key"))?
                else {
                    continue;
                };
                // Only versions VISIBLE at this snapshot count as live rows.
                let deleter = (!v.lock_only && !v.deleter.is_empty()).then_some(v.deleter);
                if !matches!(
                    view.snapshot().row_visible(v.creator, deleter, view.services().status.as_ref()),
                    cascade_txn_api::RowVisibility::Live
                ) {
                    continue;
                }
                if committed_keys.iter().any(|(kk, _)| *kk == k) {
                    // Two distinct committed rows on one key — the unique
                    // check's own-word rules already forgave same-row
                    // versions above (only Live versions reach here), so
                    // these are two rows.
                    txn.mark_failed();
                    return Err(TamError::StatementFailed {
                        cause: FailCause::UniqueViolation {
                            index: def.id,
                            key: k,
                        },
                    });
                }
                committed_keys.push((k, ()));
            }
        }
        Ok(())
    }

    async fn truncate(&self, _ctx: &OpCtx<'_>, txn: &mut TxnCtx) -> Result<(), TamError> {
        self.enter(txn, true)?;
        {
            let st = self.inner.state.lock().expect("fake lock");
            // A second concurrent truncate is refused BEFORE allocating a
            // write id (S4.11's refused-write law — N10).
            if st.truncate_pending.is_some() {
                return Err(TamError::Unsupported("concurrent truncate"));
            }
        }
        txn.write_xid(); // a write, so the context owns an id
        let top = txn.xid().expect("wrote"); // on_txn_end fires with the TOP
        {
            let mut st = self.inner.state.lock().expect("fake lock");
            // Nothing is marked dead yet: the new segment takes effect at
            // commit (design §6.12). The truncating txn sees an empty table
            // via truncation_hides; everyone else sees the rows live.
            st.truncate_pending = Some(top);
        }
        txn.record_stamp(StampPos::engine_new());
        Ok(())
    }

    fn maintenance(&self) -> Self::Maint {
        FakeMaint { table: Arc::clone(&self.inner), cursor: 0 }
    }
}

use cascade_txn_api::StampPos;

/// The fake's maintenance step (design §8.6): visits at most
/// `budget.pages × 64` versions per call; marks a version dead when no
/// snapshot can see it any more (deleter committed at or below the
/// watermark, or creator aborted); relinks `next` around dead versions.
pub struct FakeMaint {
    table: Arc<super::table::FakeInner>,
    cursor: usize,
}

impl MaintenanceStep for FakeMaint {
    async fn step(&mut self, _ctx: &OpCtx<'_>, budget: Budget) -> Progress {
        let limit = self.cursor + (budget.pages as usize * 64).max(1);
        let (watermark, injected) = {
            let st = self.table.state.lock().expect("fake lock");
            (st.watermark, st.status_source.clone())
        };
        let src = MaintenanceStatus { injected };
        let more;
        let mut relink_targets: Vec<usize> = Vec::new();
        {
            let mut st = self.table.state.lock().expect("fake lock");
            for i in self.cursor..limit.min(st.versions.len()) {
                let v = &st.versions[i];
                if v.dead {
                    continue;
                }
                let deleter_committed_below = !v.deleter.is_empty()
                    && !v.lock_only
                    && matches!(
                        status_word(&src, v.deleter),
                        TxnStatus::Committed { ts } if ts <= watermark
                    );
                let creator_aborted = matches!(
                    status_word(&src, v.creator),
                    TxnStatus::Aborted
                );
                if deleter_committed_below || creator_aborted {
                    st.versions[i].dead = true;
                    relink_targets.push(i);
                }
            }
            more = limit < st.versions.len();
            self.cursor = limit.min(st.versions.len());
            // Relink next around dead versions.
            for dead in relink_targets {
                let next = st.versions[dead].next;
                for v in &mut st.versions {
                    if v.next == Some(dead) {
                        v.next = next;
                    }
                }
            }
        }
        Progress { more }
    }
}

/// The maintenance status source: forwarded to the injected source when one
/// is wired (the harness/server's world); without one, an uncommitted word
/// reads as in-progress — the conservative verdict that never dead-marks a
/// row an open writer still needs.
struct MaintenanceStatus {
    injected: Option<std::sync::Arc<dyn cascade_txn_api::VisibilitySource>>,
}
impl cascade_txn_api::VisibilitySource for MaintenanceStatus {
    fn status(&self, xid: cascade_types::TxnId) -> TxnStatus {
        match &self.injected {
            Some(src) => src.status(xid),
            None => TxnStatus::InProgress { top: xid },
        }
    }
}

use cascade_txn_api::TxnStatus;
