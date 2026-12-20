//! The fake table (access-api design §8): versions, resolution in both
//! flavours, the conflict check, the wait loop, the unique check,
//! speculative insertions, error injection, and maintenance. Never holds its
//! mutex across an await: read, release, wait, read again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cascade_pgtypes::KeyBytes;
use cascade_txn_api::{LockMode, ReadView, SpecId, TxnCtx, TxnStatus, VisibilitySource, WaitFor, Waited};
use cascade_types::{
    DatabaseId, Hlc, OpCtx, PageId, PageKind, SegmentId, TxnId, VersionWord,
};

use crate::caps::{AmCapabilities, TableStats};
use crate::descriptor::{IndexDef, KeyShape, TableDescriptor};
use crate::error::{FailCause, TamError};
use crate::ids::{ColId, IndexId, TableHandle};
use crate::keys::{encode_key, unique_probe_key};
use crate::locator::{index_key_lock, RowLocator};
use crate::outcome::{Conflict, RowLockMode, SpeculativeResult, WaitPolicy};
use crate::row::{ColumnSet, Datum, Row};
use cascade_txn_api::RowVisibility;

/// Which locator shape the fake hands out (design §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocatorFlavour {
    /// `RowLocator::Tid` naming one version.
    Heap,
    /// `RowLocator::Pk` naming the row's primary key.
    Iot,
}

/// Tunables (design §8.1).
#[derive(Debug, Clone)]
pub struct FakeConfig {
    /// `RowTooLarge` above it (default 8 000).
    pub max_row_bytes: usize,
    /// `None`: the flavour's defaults (§8.2's capability table).
    pub caps: Option<AmCapabilities>,
}

impl Default for FakeConfig {
    fn default() -> Self {
        FakeConfig { max_row_bytes: 8_000, caps: None }
    }
}

/// One version of one row (design §8.1). Index = its `VersionId`.
#[derive(Debug, Clone)]
pub(crate) struct Version {
    /// Index into the versions vec; stable for the table's life.
    pub(crate) id: usize,
    pub(crate) creator: VersionWord,
    pub(crate) deleter: VersionWord,
    /// The deleter is a lock stamp (`FOR UPDATE`/`NO KEY UPDATE`), not a
    /// delete: reads ignore it.
    pub(crate) lock_only: bool,
    /// The lock/delete stamp hits a key column (W3: the update would change
    /// the key), so it conflicts with `KeyShare`.
    pub(crate) updates_key: bool,
    /// The newer version of the same row (both flavours).
    pub(crate) next: Option<usize>,
    /// `encode_key` of the primary key, when the table has one.
    pub(crate) pk: Option<KeyBytes>,
    pub(crate) row: Row,
    /// Removed by maintenance.
    pub(crate) dead: bool,
}

pub(crate) struct FakeState {
    pub(crate) versions: Vec<Version>,
    pub(crate) indexes: Vec<IndexDef>,
    pub(crate) specs: HashMap<SpecId, usize>,
    /// Maintenance horizon (test hook, D-12 stand-in).
    pub(crate) watermark: Hlc,
    /// Error injection (§8.5).
    inject: Inject,
    /// The truncate pending flag (§8.3): the txn that truncated, while its
    /// transaction is open.
    pub(crate) truncate_pending: Option<TxnId>,
    /// The status source maintenance resolves aborted creators through
    /// (injected by the harness/server; stamped committed words need none).
    pub(crate) status_source: Option<std::sync::Arc<dyn cascade_txn_api::VisibilitySource>>,
    /// The arbitrating (index, key) of open speculative insertions, for the
    /// abort wake signal, keyed by spec token (a FIFO would pop stale
    /// entries from never-aborted tokens — S8.3's hang).
    pub(crate) spec_keys: HashMap<SpecId, (IndexId, KeyBytes)>,
    /// The planner's stats (design §8.1).
    pub(crate) stats: TableStats,
}

impl Default for FakeState {
    fn default() -> Self {
        FakeState {
            versions: Vec::new(),
            indexes: Vec::new(),
            specs: HashMap::new(),
            watermark: Hlc(0),
            inject: Inject::default(),
            stats: TableStats::default(),
            truncate_pending: None,
            spec_keys: HashMap::new(),
            status_source: None,
        }
    }
}

#[derive(Default)]
struct Inject {
    armed: bool,
    countdown: u32,
}

/// The fake engine's table (design §8.1). `Clone` — all clones share state.
#[derive(Clone)]
pub struct FakeTable {
    pub(crate) inner: Arc<FakeInner>,
}

pub(crate) struct FakeInner {
    pub(crate) caps: AmCapabilities,
    pub(crate) desc: TableDescriptor,
    pub(crate) flavour: LocatorFlavour,
    pub(crate) cfg: FakeConfig,
    pub(crate) state: Mutex<FakeState>,
}

/// The transaction's status source (services.status).
fn src_of(txn: &TxnCtx) -> &dyn VisibilitySource {
    txn.services().status.as_ref()
}

/// The current statement's sub-transaction id, when allocated.
fn stmt_sub(txn: &TxnCtx) -> Option<TxnId> {
    txn.stmt_sub()
}

/// Does THIS view's transaction see the table as truncated? Only the
/// truncating transaction does, while its truncate is pending (design
/// §6.12: the new segment takes effect at commit).
pub(crate) fn truncation_hides(st: &FakeState, view: &ReadView) -> bool {
    match st.truncate_pending {
        Some(top) => view.snapshot().own.is_some_and(|o| o.top == top),
        None => false,
    }
}

/// A `VersionWord`'s resolved status: a stamped word carries its commit; an
/// uncommitted one resolves through the status source; empty reads aborted.
pub(crate) fn status_word(src: &dyn cascade_txn_api::VisibilitySource, w: VersionWord) -> TxnStatus {
    if w.is_empty() {
        TxnStatus::Aborted
    } else if w.is_uncommitted() {
        src.status(w.xid())
    } else {
        TxnStatus::Committed { ts: w.commit_ts() }
    }
}

/// The entry key of `v` in unique index `idx`: `None` when any key column is
/// null (nulls are distinct — they never conflict, S7.5).
fn version_entry_key(v: &Version, idx: &IndexDef) -> Option<KeyBytes> {
    for c in &idx.key_columns {
        if matches!(v.row.0[c.0 as usize], Datum::Null) {
            return None;
        }
    }
    encode_key(&v.row, &idx.key_columns).ok()
}

impl FakeTable {
    /// A fresh, empty table for `desc`.
    pub fn new(
        desc: TableDescriptor,
        flavour: LocatorFlavour,
        cfg: FakeConfig,
    ) -> Result<Self, TamError> {
        desc.validate()?;
        let caps = cfg.caps.unwrap_or(match flavour {
            LocatorFlavour::Heap => AmCapabilities {
                ordered_scans: false,
                mark_restore: false,
                index_only: true,
                count_star_fast: false,
            },
            LocatorFlavour::Iot => AmCapabilities {
                ordered_scans: true,
                mark_restore: true,
                index_only: true,
                count_star_fast: false,
            },
        });
        let indexes = desc.indexes.clone();
        Ok(FakeTable {
            inner: Arc::new(FakeInner {
                caps,
                desc,
                flavour,
                cfg,
                state: Mutex::new(FakeState {
                    indexes,
                    ..FakeState::default()
                }),
            }),
        })
    }

    /// Maintenance horizon (test hook, D-12's stand-in).
    pub fn set_watermark(&self, ts: Hlc) {
        self.inner.state.lock().expect("fake lock").watermark = ts;
    }

    /// The call after `n` more entry calls fails with `Io("injected")` and
    /// poisons the transaction (S10.2).
    pub fn inject_io(&self, after_calls: u32) {
        let mut st = self.inner.state.lock().expect("fake lock");
        st.inject.countdown = after_calls;
        st.inject.armed = true;
    }

    /// The end-of-transaction hook (R-T9): the harness wires the world's
    /// `on_end` here, so a pending truncate takes effect at COMMIT (dead
    /// marks go global) and vanishes on ABORT (nothing was marked — F10: an
    /// abort never resurrects maintenance-dead versions).
    pub fn on_txn_end(&self, top: TxnId, committed: bool) {
        let mut st = self.inner.state.lock().expect("fake lock");
        if st.truncate_pending == Some(top) {
            if committed {
                for v in &mut st.versions {
                    v.dead = true;
                }
            }
            st.truncate_pending = None;
        }
    }

    /// Injects the status source maintenance resolves through (the
    /// harness/server wires the world's; stamped committed words resolve
    /// without it).
    pub fn set_status_source(&self, src: std::sync::Arc<dyn cascade_txn_api::VisibilitySource>) {
        self.inner.state.lock().expect("fake lock").status_source = Some(src);
    }

    /// The table's version count (test observable).
    pub fn version_count(&self) -> usize {
        self.inner.state.lock().expect("fake lock").versions.len()
    }

    pub(crate) fn locator_of(&self, st: &FakeState, id: usize) -> RowLocator {
        match self.inner.flavour {
            LocatorFlavour::Heap => {
                let rel = self.inner.desc.rel;
                RowLocator::Tid(crate::ids::Tid {
                    page: PageId {
                        db: DatabaseId(0),
                        segment: SegmentId(rel.0 as u32),
                        page_no: (id >> 16) as u32,
                        kind: PageKind::Data,
                    },
                    slot: (id & 0xFFFF) as u16,
                })
            }
            LocatorFlavour::Iot => {
                RowLocator::Pk(st.versions[id].pk.clone().expect("iot version carries pk"))
            }
        }
    }

    /// The version index a locator names (for a Pk: the newest version with
    /// that pk).
    pub(crate) fn resolve_index(&self, st: &FakeState, loc: &RowLocator) -> Option<usize> {
        match loc {
            RowLocator::Tid(t) => {
                let id = ((t.page.page_no as usize) << 16) | t.slot as usize;
                (id < st.versions.len()).then_some(id)
            }
            RowLocator::Pk(k) => st
                .versions
                .iter()
                .enumerate()
                .filter(|(_, v)| v.pk.as_ref() == Some(k) && !v.dead)
                .map(|(i, _)| i)
                .max(),
        }
    }

    /// The chain end (newest version) from any version of the row. HEAP
    /// chains are ROW-based (`next` — a pk change is just a column update);
    /// IOT chains are PER KEY (a pk change splits the row across keys, and
    /// a key's resolution must never cross the move — S3.2's law).
    pub(crate) fn chain_end(st: &FakeState, id: usize, flavour: LocatorFlavour) -> usize {
        match flavour {
            LocatorFlavour::Heap => {
                let mut id = id;
                while let Some(n) = st.versions[id].next {
                    id = n;
                }
                id
            }
            LocatorFlavour::Iot => {
                // The pk of the version the caller resolved — versions of a
                // different key (a pk move's new versions) are not part of
                // this chain.
                if let Some(pk) = st.versions[id].pk.clone() {
                    st.versions
                        .iter()
                        .enumerate()
                        .filter(|(_, v)| v.pk.as_ref() == Some(&pk) && !v.dead)
                        .map(|(i, _)| i)
                        .max()
                        .unwrap_or(id)
                } else {
                    id
                }
            }
        }
    }

    /// The older version of `id` in its chain: heap via `next`'s naming
    /// version; IOT via the same-pk version below it.
    pub(crate) fn older(st: &FakeState, id: usize, flavour: LocatorFlavour) -> Option<usize> {
        match flavour {
            LocatorFlavour::Heap => st
                .versions
                .iter()
                .enumerate()
                .find(|(_, v)| v.next == Some(id))
                .map(|(i, _)| i),
            LocatorFlavour::Iot => {
                let pk = st.versions[id].pk.clone()?;
                st.versions
                    .iter()
                    .enumerate()
                    .filter(|(i, v)| *i < id && v.pk.as_ref() == Some(&pk))
                    .map(|(i, _)| i)
                    .max()
            }
        }
    }

    /// Entry steps every call runs first (design §6 notes): live check,
    /// schema-version check for writes, then I/O injection.
    pub(crate) fn enter(&self, txn: &mut TxnCtx, is_write: bool) -> Result<(), TamError> {
        if let Err(l) = txn.check_live() {
            // Fencing leaves the outcome unknown: poison before returning
            // (layer §6.11), so every later call reports Poisoned.
            if let cascade_txn_api::Liveness::Fenced { .. } = l {
                txn.poison(cascade_txn_api::Poison::Fenced);
            }
            return Err(l.into());
        }
        if is_write && txn.stmt().schema_version.0 < self.inner.desc.schema_version.0 {
            return Err(TamError::SchemaStale {
                min_leased: self.inner.desc.schema_version,
            });
        }
        let fail = {
            let mut st = self.inner.state.lock().expect("fake lock");
            if st.inject.countdown > 0 {
                st.inject.countdown -= 1;
                false
            } else if st.inject.armed {
                st.inject.armed = false;
                true
            } else {
                false
            }
        };
        if fail {
            txn.poison(cascade_txn_api::Poison::Io);
            return Err(TamError::Io("injected".into()));
        }
        Ok(())
    }

    /// The version's read verdict (lock-only deleters read as absent).
    pub(crate) fn verdict(view: &ReadView, v: &Version) -> RowVisibility {
        let deleter = if v.deleter.is_empty() || v.lock_only {
            None
        } else {
            Some(v.deleter)
        };
        view.snapshot()
            .row_visible(v.creator, deleter, view.services().status.as_ref())
    }

    /// Resolve a locator to its visible version (design §8.2's table).
    pub(crate) fn resolve_visible(&self, view: &ReadView, loc: &RowLocator) -> Option<usize> {
        let st = self.inner.state.lock().expect("fake lock");
        if truncation_hides(&st, view) {
            return None; // the truncating txn sees the table empty
        }
        let mut id = self.resolve_index(&st, loc)?;
        match self.inner.flavour {
            LocatorFlavour::Heap => {
                // Walk newer-wards: Live → that version; Deleted → hop to
                // the next version, or gone; NotBornYet → gone.
                loop {
                    let v = &st.versions[id];
                    match Self::verdict(view, v) {
                        RowVisibility::Live => return Some(id),
                        RowVisibility::Deleted { .. } => id = v.next?,
                        RowVisibility::NotBornYet => return None,
                    }
                }
            }
            LocatorFlavour::Iot => {
                // Walk older-wards from the chain end — the chain is PER KEY
                // (chain_end never crosses a pk move): first Live → that
                // version; a visible delete before any Live → gone.
                let end = Self::chain_end(&st, id, self.inner.flavour);
                let mut cur = Some(end);
                while let Some(i) = cur {
                    match Self::verdict(view, &st.versions[i]) {
                        RowVisibility::Live => return Some(i),
                        RowVisibility::Deleted { .. } => return None,
                        RowVisibility::NotBornYet => cur = Self::older(&st, i, self.inner.flavour),
                    }
                }
                None
            }
        }
    }

    /// Sleep on `holder` (or, for a speculative arbitration, on the KEY —
    /// abort_speculative signals it even though the winner's txn is still
    /// open, design §6.9/§8.3). Returns the outcome: `TimedOut` means the
    /// caller surfaces `InProgress`, not a retry — retrying on expiry would
    /// loop forever.
    pub(crate) async fn wait_for(
        txn: &TxnCtx,
        target: WaitTarget,
    ) -> Result<Waited, TamError> {
        let waiter = txn.xid().expect("waiter has written");
        let waits = txn.services().waits.clone();
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(
            cascade_types::TenantContext::for_database(DatabaseId(1)),
            &span,
        );
        let deadline = txn.wait_deadline();
        let what = match target {
            WaitTarget::Txn(h) => WaitFor::Txn(h),
            WaitTarget::Key(idx, k) => WaitFor::Key(index_key_lock(idx, &k)),
        };
        match waits.wait(&ctx, waiter, what, deadline).await {
            Waited::Deadlock => Err(TamError::Deadlock),
            Waited::LockTimeout => Err(TamError::LockTimeout),
            other => Ok(other),
        }
    }

    /// The conflict check (design §8.3) on the newest version, run to
    /// completion (waits included). Returns the resolved verdict.
    pub(crate) async fn conflict_check(
        &self,
        txn: &mut TxnCtx,
        loc: &RowLocator,
        mode: RowLockMode,
        wait: WaitPolicy,
    ) -> Result<ConflictOutcome, TamError> {
        loop {
            let view = txn.read_view();
            let me = txn.xid();
            let src = view.services().status.as_ref();
            // Resolve FIRST — resolve_visible takes the state lock itself;
            // calling it under our own guard would self-deadlock.
            let Some(target) = self.resolve_visible(&view, loc) else {
                return Ok(ConflictOutcome::NotVisible);
            };
            let (newest, holder, after_snapshot) = {
                let st = self.inner.state.lock().expect("fake lock");
                let newest = Self::chain_end(&st, target, self.inner.flavour);
                let v = &st.versions[newest];
                if v.dead {
                    return Ok(ConflictOutcome::NotVisible);
                }
                // 1. Deleted by my own earlier statement → gone for us.
                if let RowVisibility::Deleted { own: true } =
                    view.snapshot().row_visible(v.creator, Some(v.deleter).filter(|d| !d.is_empty() && !v.lock_only), src)
                {
                    return Ok(ConflictOutcome::NotVisible);
                }
                // 2. Creator or deleter (not lock-only) another's in-flight.
                let word_holder = |w: VersionWord| -> Option<TxnId> {
                    if let TxnStatus::InProgress { top } = status_word(src, w) {
                        if Some(top) != me {
                            return Some(top);
                        }
                    }
                    None
                };
                let mut holder = word_holder(v.creator);
                if holder.is_none() && !v.lock_only {
                    holder = word_holder(v.deleter);
                }
                // 3. Lock-only stamp by another's in-flight txn, conflicting
                //    mode.
                if holder.is_none() && v.lock_only {
                    if let TxnStatus::InProgress { top } = status_word(src, v.deleter) {
                        if Some(top) != me {
                            let stamp_mode = if v.updates_key {
                                RowLockMode::Update
                            } else {
                                RowLockMode::NoKeyUpdate
                            };
                            if mode.conflicts_with(stamp_mode) {
                                holder = Some(top);
                            }
                        }
                    }
                }
                // 4. Manager locks conflicting with the requested mode. The
                // check runs against the key where the row NOW lives (the
                // newest version's locator) — locks follow the row via
                // copy_locks, so a caller holding an older locator still
                // sees the holders (S4.5/S4.6's moved-row cases).
                if holder.is_none() {
                    let rel = self.inner.desc.rel;
                    let key = self.locator_of(&st, newest).lock_key(rel);
                    let me_top = me.unwrap_or(TxnId(u64::MAX));
                    holder = view
                        .services()
                        .locks
                        .conflicting(&key, me_top, mode.to_txn())
                        .into_iter()
                        .map(|h| h.xid)
                        .next();
                }
                // 5. Committed after our snapshot.
                let mut after = None;
                for w in [Some(v.creator), (!v.deleter.is_empty() && !v.lock_only).then_some(v.deleter)]
                    .into_iter()
                    .flatten()
                {
                    if let Visibility::CommittedAfterSnapshot { commit_ts } =
                        view.snapshot().visible(w, src)
                    {
                        after = Some(commit_ts);
                        break;
                    }
                }
                (newest, holder, after)
            };
            if let Some(h) = holder {
                return match wait {
                    WaitPolicy::DontWait => {
                        Ok(ConflictOutcome::Conflict(Conflict::InProgress { holder: h }))
                    }
                    WaitPolicy::SkipLocked => Ok(ConflictOutcome::NotVisible),
                    WaitPolicy::Wait => {
                        // Waiting commits the write: allocate the id now
                        // (S4.11's law covers refused waits only).
                        txn.write_xid();
                        match Self::wait_for(txn, WaitTarget::Txn(h)).await? {
                        Waited::Resolved => continue,
                        // The bound expired: the executor decides (design
                        // §8.4) — the value, never a retry.
                        Waited::TimedOut => Ok(ConflictOutcome::Conflict(
                            Conflict::InProgress { holder: h },
                        )),
                        Waited::Deadlock | Waited::LockTimeout => unreachable!("mapped in wait_for"),
                        }
                    }
                };
            }
            if let Some(commit_ts) = after_snapshot {
                let st = self.inner.state.lock().expect("fake lock");
                let latest = self.locator_of(&st, newest);
                return Ok(match wait {
                    WaitPolicy::SkipLocked => ConflictOutcome::NotVisible,
                    _ => ConflictOutcome::Conflict(Conflict::CommittedAfterSnapshot {
                        commit_ts,
                        latest: Some(latest),
                    }),
                });
            }
            return Ok(ConflictOutcome::Proceed { newest });
        }
    }

    /// The unique check (layer §11.4) for index `idx` and probe key `k`,
    /// over the latest state, waits included. `exclude` names the version
    /// the caller just wrote (its own row — never a duplicate of itself);
    /// every OTHER version matching the key conflicts, including this
    /// statement's earlier inserts (PostgreSQL rejects those too).
    pub(crate) async fn unique_check(
        &self,
        txn: &mut TxnCtx,
        idx: &IndexDef,
        k: &KeyBytes,
        arbitrating: bool,
        exclude: Option<usize>,
    ) -> Result<Option<SpeculativeResult>, TamError> {
        'outer: loop {
            let view = txn.read_view();
            let me = txn.xid();
            let src = view.services().status.as_ref();
            {
                let st = self.inner.state.lock().expect("fake lock");
                if truncation_hides(&st, &view) {
                    // The truncator inserts into an empty table: no version
                    // can conflict.
                    return Ok(None);
                }
            }
            // Own words at or above the statement horizon are THIS
            // statement's writes: they never conflict with themselves (a
            // check against our own fresh insert would always self-violate).
            let _own_above_horizon = |xid: TxnId| -> bool {
                let Some(own) = view.snapshot().own else {
                    return false;
                };
                if xid < own.horizon {
                    return false;
                }
                // Ours iff the word resolves under our top.
                matches!(src.status(xid), TxnStatus::InProgress { top } if top == own.top)
            };
            let mut taken = false;
            let mut taken_invisible: Option<Hlc> = None;
            let wait_holder = {
                let st = self.inner.state.lock().expect("fake lock");
                let mut wait_holder: Option<TxnId> = None;
                for v in st.versions.iter() {
                if v.dead {
                    continue;
                }
                let Some(entry) = version_entry_key(v, idx) else {
                    continue;
                };
                if entry != *k {
                    continue;
                }
                // The caller's own just-written row never duplicates itself;
                // every OTHER version matching the key conflicts — including
                // this statement's earlier inserts (PG rejects those too).
                if Some(v.id) == exclude {
                    continue;
                }
                let create = v.creator;
                let delete = (!v.lock_only && !v.deleter.is_empty()).then_some(v.deleter);
                // A row MY OWN transaction deleted (delete word resolving
                // under my top, in progress) is key-free for my re-insert —
                // PostgreSQL allows delete-then-reinsert of one key within a
                // transaction, at any statement distance. SKIP the version:
                // nulling the word still convicted at row 4, and made row 1
                // (own aborted specs) unreachable (round-2 N2).
                let delete = if let Some(d) = delete {
                    let own_delete = d.is_uncommitted()
                        && matches!(
                            src.status(d.xid()),
                            TxnStatus::InProgress { top } if Some(top) == me
                        );
                    if own_delete {
                        continue;
                    }
                    Some(d)
                } else {
                    None
                };
                let c = status_word(src, create);
                let d = delete.map(|w| status_word(src, w));
                // Row 1: create and delete name the same in-progress txn —
                // an aborted speculative insertion (a FOREIGN txn's spec
                // abort; our own is skipped above).
                if let (TxnStatus::InProgress { top: ct }, Some(TxnStatus::InProgress { top: dt })) =
                    (c, d)
                {
                    if ct == dt {
                        continue;
                    }
                }
                // Row 2: creator aborted, or deleter committed — key free.
                if matches!(c, TxnStatus::Aborted) {
                    continue;
                }
                if matches!(d, Some(TxnStatus::Committed { .. })) {
                    continue;
                }
                // Row 3: another transaction's create or delete in flight —
                // wait, then redo the whole check. The holder is collected
                // now; the await happens after the state guard ends.
                let word_holder = |w: VersionWord| -> Option<TxnId> {
                    if let TxnStatus::InProgress { top } = status_word(src, w) {
                        if Some(top) != me {
                            return Some(top);
                        }
                    }
                    None
                };
                if let Some(h) = word_holder(create).or_else(|| delete.and_then(word_holder)) {
                    wait_holder = Some(h);
                    break;
                }
                // Row 4: taken — create is committed or our own, and the
                // delete is empty, aborted, or another's in-flight (which
                // row 3 already waited out; reaching here means it resolved
                // free or is ours).
                taken = true;
                if arbitrating && !matches!(view.snapshot().visible(create, src), Visibility::Visible)
                {
                    if let TxnStatus::Committed { ts } = c {
                        taken_invisible = Some(ts);
                    }
                }
                }
                wait_holder
            };
            if let Some(h) = wait_holder {
                txn.write_xid();
                let target = if arbitrating {
                    WaitTarget::Key(idx.id, k.clone())
                } else {
                    WaitTarget::Txn(h)
                };
                match Self::wait_for(txn, target).await? {
                    Waited::Resolved => continue 'outer,
                    // Bound expiry on a pre-row-step check is a value (the
                    // holder is still in the way).
                    Waited::TimedOut => {
                        return Ok(Some(SpeculativeResult::KeyBusy(Conflict::InProgress {
                            holder: h,
                        })))
                    }
                    Waited::Deadlock | Waited::LockTimeout => {
                        unreachable!("mapped in wait_for")
                    }
                }
            }
            if let Some(ts) = taken_invisible {
                return Ok(Some(SpeculativeResult::KeyBusy(
                    Conflict::CommittedAfterSnapshot { commit_ts: ts, latest: None },
                )));
            }
            if taken {
                return Ok(Some(SpeculativeResult::UniqueViolation {
                    index: idx.id,
                    key: k.clone(),
                }));
            }
            return Ok(None);
        }
    }

    pub(crate) fn unique_indexes(&self) -> Vec<IndexDef> {
        self.inner
            .state
            .lock()
            .expect("fake lock")
            .indexes
            .iter()
            .filter(|i| i.unique)
            .cloned()
            .collect()
    }

    /// The unique checks that run after the row step (insert step 4, update
    /// step 4): a violation marks the transaction failed (D-14). `exclude`
    /// names the version just written — a row never duplicates itself.
    pub(crate) async fn post_row_unique_checks(
        &self,
        txn: &mut TxnCtx,
        row: &Row,
        exclude: Option<usize>,
    ) -> Result<(), TamError> {
        for idx in self.unique_indexes() {
            let Some(k) = unique_probe_key(row, &idx.key_columns)
                .map_err(|_| TamError::Unsupported("NUL in a text key"))?
            else {
                continue; // nulls are distinct; no check
            };
            match self.unique_check(txn, &idx, &k, false, exclude).await? {
                None => {}
                Some(SpeculativeResult::UniqueViolation { index, key }) => {
                    txn.mark_failed();
                    return Err(TamError::StatementFailed {
                        cause: FailCause::UniqueViolation { index, key },
                    });
                }
                // A wait that expired after the row step is a failure, not a
                // value (D-14): commit is blocked until rollback.
                Some(SpeculativeResult::KeyBusy(Conflict::InProgress { holder })) => {
                    txn.mark_failed();
                    return Err(TamError::StatementFailed {
                        cause: FailCause::WaitExpired { holder },
                    });
                }
                Some(_) => unreachable!("non-arbitrating check yields violations only"),
            }
        }
        Ok(())
    }

    /// The write's row step: stamp the target's deleter (when updating) and
    /// push the new version, linking the chain and copying locks (W3
    /// included).
    pub(crate) fn write_row(
        &self,
        txn: &mut TxnCtx,
        target: Option<usize>,
        new_row: &Row,
        updates_key: bool,
    ) -> Result<usize, TamError> {
        let mut st = self.inner.state.lock().expect("fake lock");
        let xid = txn.write_xid();
        let pk = self
            .pkey_cols()
            .map(|cols| encode_key(new_row, &cols))
            .transpose()
            .map_err(|_| TamError::Unsupported("NUL in a text key"))?;
        let id = st.versions.len();
        st.versions.push(Version {
            id,
            creator: VersionWord::uncommitted(xid),
            deleter: VersionWord::EMPTY,
            lock_only: false,
            updates_key,
            next: None,
            pk,
            row: new_row.clone(),
            dead: false,
        });
        txn.record_stamp(StampPos::engine_new());
        if let Some(t) = target {
            // W3 (layer §6.10): if the newest's deleter is a lock-only stamp
            // from an EARLIER statement of my own transaction (resolves
            // under my top, and is not my current statement's already-
            // allocated sub), acquire the manager lock under that earlier
            // sub-id before overwriting the stamp — the lock survives my
            // statement's eventual rollback. (`sub < top` was inverted:
            // subs always allocate AFTER their top.)
            let stale_stamp = {
                let v = &st.versions[t];
                if v.lock_only && v.deleter.is_uncommitted() {
                    let prev = v.deleter.xid();
                    matches!(
                        status_word(src_of(txn), v.deleter),
                        TxnStatus::InProgress { top } if Some(top) == txn.xid()
                    ) && Some(prev) != txn.stmt_sub()
                } else {
                    false
                }
            };
            if stale_stamp {
                let (prev, prev_updates_key) = {
                    let v = &st.versions[t];
                    (v.deleter.xid(), v.updates_key)
                };
                let rel = self.inner.desc.rel;
                let loc = self.locator_of(&st, t);
                let prev_mode = if prev_updates_key {
                    LockMode::Update
                } else {
                    LockMode::NoKeyUpdate
                };
                let _ = txn
                    .services()
                    .locks
                    .try_acquire(&loc.lock_key(rel), prev, prev_mode);
            }
            st.versions[t].next = Some(id);
            st.versions[t].deleter = VersionWord::uncommitted(xid);
            st.versions[t].lock_only = false;
            st.versions[t].updates_key = updates_key;
            let rel = self.inner.desc.rel;
            let old_loc = self.locator_of(&st, t);
            let new_loc = self.locator_of(&st, id);
            let locks = txn.services().locks.clone();
            locks.copy_locks(&old_loc.lock_key(rel), &new_loc.lock_key(rel));
        }
        txn.record_stamp(StampPos::engine_new());
        Ok(id)
    }

    pub(crate) fn pkey_cols(&self) -> Option<Vec<ColId>> {
        match &self.inner.desc.key {
            KeyShape::Primary(cols) => Some(cols.clone()),
            KeyShape::None => None,
        }
    }


    /// The unique index covering the primary key, when one is defined.
    pub(crate) fn pkey_unique_index(&self) -> Option<IndexDef> {
        let cols = self.pkey_cols()?;
        self.unique_indexes().into_iter().find(|i| i.key_columns == cols)
    }

    /// The lock mode an update to `changed` takes: Update when a key column
    /// is touched, NoKeyUpdate otherwise (layer §6.10).
    pub(crate) fn update_mode(&self, changed: &ColumnSet) -> RowLockMode {
        if self.updates_key(changed) {
            RowLockMode::Update
        } else {
            RowLockMode::NoKeyUpdate
        }
    }

    /// Does `changed` touch a primary-key column?
    pub(crate) fn updates_key(&self, changed: &ColumnSet) -> bool {
        self.pkey_cols()
            .is_some_and(|cols| cols.iter().any(|c| changed.contains(*c)))
    }

    /// Stamps the target version's deleter: `xid = write_xid()`, the
    /// lock/delete flags, and W3's manager-lock acquire when the previous
    /// stamp was our own earlier sub-id's lock-only stamp (design §8.3
    /// update step 3 / delete / lock_row).
    pub(crate) fn stamp_deleter(
        &self,
        txn: &mut TxnCtx,
        target: usize,
        updates_key: bool,
        lock_only: bool,
    ) -> Result<(), TamError> {
        let xid = txn.write_xid();
        {
            let mut st = self.inner.state.lock().expect("fake lock");
            // W3 (layer §6.10): if the row carries a lock-only stamp from an
            // EARLIER statement of my own transaction, acquire the manager
            // lock under that earlier sub-id before overwriting the stamp —
            // the lock survives my statement's eventual rollback.
            let prev_sub = {
                let v = &st.versions[target];
                if v.lock_only && v.deleter.is_uncommitted() {
                    let prev = v.deleter.xid();
                    let mine = matches!(
                        status_word(src_of(txn), v.deleter),
                        TxnStatus::InProgress { top } if Some(top) == txn.xid()
                    ) && Some(prev) != stmt_sub(txn);
                    mine.then_some(prev)
                } else {
                    None
                }
            };
            if let Some(prev) = prev_sub {
                let rel = self.inner.desc.rel;
                let loc = self.locator_of(&st, target);
                let prev_updates_key = st.versions[target].updates_key;
                let prev_mode = if prev_updates_key {
                    LockMode::Update
                } else {
                    LockMode::NoKeyUpdate
                };
                let _ = txn
                    .services()
                    .locks
                    .try_acquire(&loc.lock_key(rel), prev, prev_mode);
            }
            let v = &mut st.versions[target];
            v.deleter = VersionWord::uncommitted(xid);
            v.lock_only = lock_only;
            v.updates_key = updates_key;
        }
        txn.record_stamp(StampPos::engine_new());
        Ok(())
    }

    /// The index definition with `id`, or `Unsupported`.
    pub(crate) fn index_by_id(&self, id: IndexId) -> Result<IndexDef, TamError> {
        self.unique_indexes()
            .into_iter()
            .find(|i| i.id == id)
            .or_else(|| {
                self.inner
                    .state
                    .lock()
                    .expect("fake lock")
                    .indexes
                    .iter()
                    .find(|i| i.id == id)
                    .cloned()
            })
            .ok_or(TamError::Unsupported("unknown index"))
    }

    /// Speculative-abort bookkeeping: the arbitrating index and key, for the
    /// wake signal (design §8.3 abort_speculative), keyed by spec token.
    pub(crate) fn remember_spec_key(&self, spec: SpecId, index: IndexId, key: KeyBytes) {
        self.inner
            .state
            .lock()
            .expect("fake lock")
            .spec_keys
            .insert(spec, (index, key));
    }

    pub(crate) fn take_spec_key(&self, spec: &SpecId) -> Option<(IndexId, KeyBytes)> {
        self.inner
            .state
            .lock()
            .expect("fake lock")
            .spec_keys
            .remove(spec)
    }

    /// Row size for `RowTooLarge` (design §8.3 insert step 1).
    pub(crate) fn row_size(row: &Row) -> usize {
        row.0
            .iter()
            .map(|d| match d {
                Datum::Text(s) => s.len(),
                _ => 8,
            })
            .sum()
    }

    pub(crate) fn handle(&self) -> TableHandle {
        TableHandle { rel: self.inner.desc.rel, scope: self.inner.desc.scope }
    }
}

use cascade_txn_api::{StampPos, Visibility};

/// What a wait should park on: a transaction, or a unique-index key (the
/// speculative-insertion wake).
pub(crate) enum WaitTarget {
    Txn(TxnId),
    Key(IndexId, KeyBytes),
}

pub(crate) enum ConflictOutcome {
    Proceed { newest: usize },
    NotVisible,
    Conflict(Conflict),
}
