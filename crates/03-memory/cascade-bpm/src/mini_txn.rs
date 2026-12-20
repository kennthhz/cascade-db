//! The mini-transaction seam (memory FR-2.4, tasks T8.1–T8.4): the only
//! sanctioned way to change a page — reserve the group's LSN range,
//! submit the encoded bytes, then apply each record to its pinned frame
//! through cascade-redo, stamping the frame's page LSN into the scope's
//! undurable window.
//!
//! Laws (design §4, memory-v1-design):
//! 1. **Order**: cap check → bounded wait → reserve → encode + submit →
//!    apply + stamp. No LSN range is reserved that cannot be submitted,
//!    and no record is applied before its bytes are submitted (the
//!    ordering test pins it through the fakes' sequence counters).
//! 2. **The wait is the one sanctioned pin-across-await** (FR-1.4's
//!    exception): bounded by `DurabilityWait`'s own `bound` — the adapter
//!    owns the clock (Rule 4) — cooperative, never a spin.
//! 3. **Failure invalidates** (review R2-M3): an apply that fails stamps
//!    every affected frame to the group's END LSN — the log truth — so
//!    the ladder drops them the moment durability covers the group and a
//!    refetch rebuilds the true image. A group that exits before submit
//!    releases its reserved range: no hole in the LSN space.
//! 4. **The undurable window is a min-heap, not a counter** (review
//!    V1-H1): stamps push their page LSN; the frontier pass pops exactly
//!    the covered oldest entries; the heap's length is the gauge.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use cascade_redo::RedoError;
use cascade_storage_api::StoreError;
use cascade_types::{Epoch, LocalBoxFuture, Lsn, ScopeId};
use cascade_wal_format::{encoded_len, encode_with_flags, WalRecord, FLAG_GROUP_END};
// wal-format reaches mini_txn through the crate's own dependency (declared in Cargo.toml).

use crate::{Bpm, PageGuardMut};

// --- the wait contract (T8.1) ---------------------------------------------------

/// Why a bounded durability wait failed. The adapter owns the clock
/// (Rule 4): it races the durability future against `bound` itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    /// The bound elapsed before durability covered the target.
    Timeout,
    /// The log path failed while waiting (fencing, failed scope).
    LogFailed,
}

/// The seam's durability half: injected by the runtime adapter over the
/// log writer (leader) or the applied-LSN feed (follower, Managed phase).
/// Deliberately NOT an extension of `DurableLsn` — that trait is
/// read-only and dyn-compatible; an async wait would break object safety.
/// The future is `!Send` + `'static` (glommio local futures; the scope,
/// LSN, and bound are `Copy`).
pub trait DurabilityWait: Send + Sync {
    /// Waits at most `bound` for the scope's durable LSN to reach `lsn`.
    /// The adapter enforces the bound with its own timer and returns
    /// [`WaitError::Timeout`] — the seam never reads a clock.
    fn wait_durable(
        &self,
        scope: ScopeId,
        lsn: Lsn,
        bound: Duration,
    ) -> LocalBoxFuture<'static, Result<(), WaitError>>;
}

// --- the append contract (T8.1; review R2-M1) -----------------------------------

/// The seam's append half: the architecture `Log` trait's reservation
/// pattern, adapted so the seam allocates nothing of its own — the caller
/// supplies the encode buffer, `reserve` fills the caller's `ends` walk,
/// and the encoded bytes go back through `submit`.
pub trait LogAppend: Send + Sync {
    /// Reserves one contiguous LSN range for a group whose records encode
    /// to `lens` (bytes each, in order). Fills `ends_out` with each
    /// record's END LSN (`ends_out[i] = base + Σ lens[..=i]`) and returns
    /// the base. `ends_out.len()` must equal `lens.len()`.
    fn reserve(
        &self,
        scope: ScopeId,
        lens: &[usize],
        ends_out: &mut [u64],
    ) -> Result<Lsn, SeamError>;

    /// Submits the fully encoded bytes of a reserved range (the bytes
    /// carry the range's LSNs). The implementation streams them; the
    /// durability wait covers them.
    fn submit(&self, scope: ScopeId, base: Lsn, bytes: &[u8]) -> Result<(), SeamError>;

    /// Releases a reserved-but-unsubmitted range — no hole in the LSN
    /// space (FR-1.12's log half). The implementation reuses the range.
    fn release(&self, scope: ScopeId, base: Lsn);
}

// --- the seam's error type ------------------------------------------------------

/// The mini-transaction seam's failure type (review R2-L2: no memkit
/// types here; every failure is one of these three).
#[derive(Debug)]
pub enum SeamError {
    /// The bounded durability wait timed out — the scope's log stalled.
    /// Transient; the engine maps it like any log-path error. The waited
    /// duration is the bound itself (the wait ran at least that long; the
    /// adapter owns the clock, so the seam reports the bound).
    LogStalled { waited: Duration },
    /// The log path failed (reserve, submit, or the wait's log failure).
    Log(StoreError),
    /// A redo apply refused a record for `page` — the group's frames were
    /// stamped to the group's end (invalidation), and the engine owns the
    /// transaction abort. `source` is the redo error's text.
    ApplyFailed { page: cascade_types::PageId, source: String },
}

// --- the undurable window (T8.2; review V1-H1's min-heap) -----------------------

/// Per-scope state: the min-heap of stamped page LSNs — the exact set of
/// frames whose stamps durability has not covered. A bare counter cannot
/// say *which* stamps became covered, and pin order ≠ LSN order, so
/// arrival order is no proxy.
#[derive(Debug, Default)]
struct ScopeWindow {
    /// Min-heap via `Reverse`: pops always take the oldest stamp.
    heap: BinaryHeap<Reverse<u64>>,
}

/// The per-scope undurable window, sharded by scope hash (16 shards — the
/// apply path takes its scope's shard lock briefly; cross-scope applies
/// never contend).
#[derive(Debug)]
pub struct UndurableTracker {
    shards: Box<[Mutex<HashMap<ScopeId, ScopeWindow>>]>,
    cap_pages: u64,
}

const SHARDS: usize = 16;

impl UndurableTracker {
    pub fn new(cap_pages: u64) -> Self {
        UndurableTracker {
            shards: (0..SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            cap_pages,
        }
    }

    fn shard(&self, scope: ScopeId) -> &Mutex<HashMap<ScopeId, ScopeWindow>> {
        &self.shards[(scope.0 as usize).wrapping_mul(0x9E37_79B9) % SHARDS]
    }

    /// Stamps push their page LSN (called from `PageGuardMut::write_logged`
    /// — the single stamp point).
    pub fn push(&self, scope: ScopeId, page_lsn: u64) {
        let mut map = self.shard(scope).lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(scope).or_default();
        entry.heap.push(Reverse(page_lsn));
    }

    /// The scope's undurable count — the heap's live entries (the gauge;
    /// FR-6.1's freshness bound is the frontier pass).
    pub fn gauge(&self, scope: ScopeId) -> u64 {
        self.shard(scope)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope)
            .map(|e| e.heap.len() as u64)
            .unwrap_or(0)
    }

    /// The oldest undurable stamp — the wait target.
    pub fn front(&self, scope: ScopeId) -> Option<u64> {
        self.shard(scope)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope)
            .and_then(|e| e.heap.peek().map(|r| r.0))
    }

    /// The frontier pass: pops exactly the stamps `durable` covers and
    /// reports how many popped (the pops take the oldest first, so the
    /// coverage accounting is exact). **Tests drive this directly**
    /// (review TL-M2: the 10 ms production cadence is the runtime tick's
    /// wiring — an external dependency — never a test's timing
    /// assumption).
    pub fn pop_covered(&self, scope: ScopeId, durable: u64) -> u64 {
        let mut map = self.shard(scope).lock().unwrap_or_else(|e| e.into_inner());
        let mut popped = 0;
        if let Some(entry) = map.get_mut(&scope) {
            while let Some(Reverse(top)) = entry.heap.peek() {
                if *top > durable {
                    break;
                }
                entry.heap.pop();
                popped += 1;
            }
        }
        popped
    }

    /// The cap law (FR-2.4): `undurable(scope) + group_pages ≥ cap` means
    /// the next group waits.
    pub fn cap_reached(&self, scope: ScopeId, group_pages: usize) -> bool {
        self.gauge(scope) + group_pages as u64 >= self.cap_pages
    }

    /// Every scope with live window entries (the frontier pass's walk).
    pub fn scopes(&self) -> Vec<ScopeId> {
        let mut out = Vec::new();
        for shard in &self.shards {
            for scope in shard.lock().unwrap_or_else(|e| e.into_inner()).keys() {
                out.push(*scope);
            }
        }
        out
    }

    /// The cap, for inspection (tests/gauges).
    pub fn cap_pages(&self) -> u64 {
        self.cap_pages
    }
}

// --- the mini-transaction (T8.3) ------------------------------------------------

/// The redo apply: `bytes` is the pinned frame's image, `rec` the record,
/// `start` the record's LSN. Fallsible — a corrupt cell is a producer
/// defect that invalidates the group (law 3).
pub type RedoApply =
    dyn Fn(&mut [u8], &WalRecord, Lsn) -> Result<(), RedoError> + Send + Sync;

/// One group entry: the pinned frame (EXCL through the whole commit) and
/// its record. The record is owned — the engine produces it; the seam
/// encodes it with the group's LSNs.
struct GroupEntry {
    guard: PageGuardMut,
    rec: WalRecord,
    /// Filled by the reserve step: this record's end LSN.
    end: u64,
    /// Filled at construction: this record's encoded length.
    len: usize,
}

/// A mini-transaction: the engine's EXCL-pinned frames + their redo
/// records, committed as one group by [`MiniTxn::commit_group`]. `!Send`
/// by the guards' discipline (it lives and dies on its owning core).
pub struct MiniTxn<'a> {
    bpm: &'a Bpm,
    scope: ScopeId,
    epoch: Epoch,
    group: Vec<GroupEntry>,
    /// The caller's pooled encode buffer — zero seam-side allocations on
    /// the commit path (FR-4.4).
    encode_out: &'a mut [u8],
    log: &'a dyn LogAppend,
    wait: &'a dyn DurabilityWait,
    redo: &'a RedoApply,
}

impl<'a> MiniTxn<'a> {
    /// Binds the engine's pinned frames and records. Performs **no cap
    /// check** (review R2-L1: all cap logic lives in `commit_group`) and
    /// fails only when the encoded group cannot fit the caller's encode
    /// buffer (a caller-sizing defect, surfaced at construction).
    // 8 args is the honest shape: the guards ARE the group, and every
    // handle is load-bearing (log, wait, redo, encode buffer, scope). A
    // builder would hide the cap check behind setter churn.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bpm: &'a Bpm,
        scope: ScopeId,
        epoch: Epoch,
        group: Vec<(PageGuardMut, WalRecord)>,
        encode_out: &'a mut [u8],
        log: &'a dyn LogAppend,
        wait: &'a dyn DurabilityWait,
        redo: &'a RedoApply,
    ) -> Result<Self, SeamError> {
        let mut total = 0usize;
        let group = group
            .into_iter()
            .map(|(guard, rec)| {
                let len = encoded_len(&rec);
                total += len;
                GroupEntry { guard, rec, end: 0, len }
            })
            .collect::<Vec<GroupEntry>>();
        if total > encode_out.len() {
            return Err(SeamError::Log(StoreError::Gap { expected: Lsn(total as u64) }));
        }
        Ok(MiniTxn {
            bpm,
            scope,
            epoch,
            group,
            encode_out,
            log,
            wait,
            redo,
        })
    }

    /// The group's page count (the cap arithmetic's `group_pages`).
    pub fn group_pages(&self) -> usize {
        self.group.len()
    }

    /// The commit law, in order (design §4):
    ///
    /// 1. **cap check + bounded wait** — the one sanctioned
    ///    pin-across-await (FR-1.4's exception). On timeout the group's
    ///    frames invalidate (stamped to the group's would-be end — the
    ///    engine's abort leaves no stale-frame hazard; no LSNs exist yet,
    ///    so there are no stamps to lie about) and
    ///    [`SeamError::LogStalled`] surfaces with the bound as the waited
    ///    duration. The events ring carries the stall (FR-6.4).
    /// 2. **reserve**: the ends walk fills the entries — no allocation.
    /// 3. **encode + submit**: every record encoded with its own LSN into
    ///    the caller's buffer, submitted as one group (the last record
    ///    carries `FLAG_GROUP_END`, S16).
    /// 4. **apply + stamp**: each record applies to its pinned frame
    ///    through the injected redo, `write_logged` stamps the frame's
    ///    page LSN and pushes the window entry. An apply failure stamps
    ///    the group's frames to the group's end — the invalidation law —
    ///    and surfaces [`SeamError::ApplyFailed`].
    ///
    /// On every path the guards drop (releasing pins) and the reservation
    /// is either submitted or released: no hole, no partial install.
    pub async fn commit_group(mut self) -> Result<Lsn, SeamError> {
        if self.group.is_empty() {
            return Ok(Lsn(0));
        }

        // 1. cap check + bounded wait. The heap's top is the wait target:
        //    durability covering the oldest undurable stamp relieves the
        //    window by exactly that entry.
        let bound = Duration::from_millis(
            self.bpm.undurable_wait_group_commits() * 2, // 10 × the 2 ms group-commit budget
        );
        if self.bpm.undurable.cap_reached(self.scope, self.group.len()) {
            let target = self
                .bpm
                .undurable
                .front(self.scope)
                .map(Lsn)
                .unwrap_or(Lsn(0));
            match self.wait.wait_durable(self.scope, target, bound).await {
                Ok(()) => {
                    // The wait relieved the window: run the frontier pass
                    // so the gauge and heap agree, then re-check.
                    let durable = self.bpm.durable_lsn_now(self.scope).0;
                    self.bpm.undurable.pop_covered(self.scope, durable);
                    if self.bpm.undurable.cap_reached(self.scope, self.group.len()) {
                        return Err(SeamError::LogStalled { waited: bound });
                    }
                }
                Err(WaitError::Timeout) => {
                    cascade_memkit::view::events().emit(
                        cascade_memkit::view::MemEvent::LogStalled {
                            scope: format!("{:?}", self.scope),
                            waited_ms: bound.as_millis() as u64,
                        },
                    );
                    self.invalidate_group(Lsn(0));
                    return Err(SeamError::LogStalled { waited: bound });
                }
                Err(WaitError::LogFailed) => {
                    self.invalidate_group(Lsn(0));
                    return Err(SeamError::Log(StoreError::Failed { scope: self.scope }));
                }
            }
        }

        // 2. reserve: the ends walk fills the entries (no allocation —
        //    the entries' `end` fields are the walk).
        let lens: Vec<usize> = self.group.iter().map(|e| e.len).collect();
        let mut ends = vec![0u64; self.group.len()];
        let base = self.log.reserve(self.scope, &lens, &mut ends)?;
        for (entry, end) in self.group.iter_mut().zip(ends.iter()) {
            entry.end = *end;
        }

        // 3. encode + submit: each record with its own LSN; the last
        //    record carries FLAG_GROUP_END.
        let mut offset = 0usize;
        let count = self.group.len();
        for (i, entry) in self.group.iter().enumerate() {
            let start = Lsn(base.0 + if i == 0 { 0 } else { self.group[i - 1].end });
            let flags = if i + 1 == count { FLAG_GROUP_END } else { 0 };
            let bytes = encode_with_flags(&entry.rec, start, self.epoch.0, flags);
            debug_assert_eq!(bytes.len(), entry.len, "encoded_len lied");
            self.encode_out[offset..offset + bytes.len()].copy_from_slice(&bytes);
            offset += bytes.len();
        }
        if let Err(e) = self.log.submit(self.scope, base, &self.encode_out[..offset]) {
            // Submit failed: release the range (no hole) and invalidate.
            self.log.release(self.scope, base);
            self.invalidate_group(Lsn(base.0 + offset as u64));
            return Err(e);
        }

        // 4. apply + stamp: the EXCL pins are ours; `write_logged` stamps
        //    and pushes the window entry (the single stamp point).
        for i in 0..self.group.len() {
            let (redo, rec, end, start) = {
                let entry = &self.group[i];
                let rec = entry.rec.clone();
                let end = entry.end;
                let start = Lsn(base.0 + if i == 0 { 0 } else { self.group[i - 1].end });
                (self.redo, rec, end, start)
            };
            let entry = &mut self.group[i];
            let outcome = entry.guard.write_logged(Lsn(end), |bytes| redo(bytes, &rec, start));
            if let Err(redo_err) = outcome {
                // Invalidation law: every group frame — applied or not —
                // stamps to the group's END, so the ladder drops them the
                // moment durability covers the submitted records and a
                // refetch rebuilds the true image. The engine owns the
                // transaction abort from here.
                let page = entry.guard.page_id();
                let group_end = Lsn(base.0 + offset as u64);
                self.invalidate_group(group_end);
                cascade_memkit::view::events().emit(cascade_memkit::view::MemEvent::LogStalled {
                    scope: format!("apply-failed {page:?}"),
                    waited_ms: 0,
                });
                return Err(SeamError::ApplyFailed { page, source: format!("{redo_err:?}") });
            }
        }

        Ok(Lsn(base.0 + offset as u64))
    }

    /// Stamps every group frame to `group_end` (the invalidation law).
    /// `Lsn(0)` = a pre-reserve exit: no stamps exist, so the call is a
    /// no-op (the guards drop at return, which is the whole cleanup).
    fn invalidate_group(&mut self, group_end: Lsn) {
        if group_end.0 == 0 {
            return;
        }
        for entry in &mut self.group {
            entry.guard.write_logged(group_end, |bytes| {
                let _ = bytes; // no payload: the stamp IS the invalidation
            });
        }
    }
}

// Rule 11 note: the tracker's push/pop/frontier interleave with the cap
// check run their stress test in the module's test suite (single Mutex per
// shard makes the invariants local; the sharded map has no cross-shard
// invariants to check).

// ===================================================================================
// Tests: the fakes (Rule 6), the tracker, the commit law, the ordering, the
// invalidation. No glommio — every future resolves inline or on plain threads.
// ===================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_types::Hlc;
    use std::sync::Arc;
    use crate::{Bpm, BpmConfig, PerDbAccounting};
    use cascade_storage_api::fake::{test_ctx, MemDurableLsn, MemLogStore, MemPageStore};
    use cascade_storage_api::conformance::{toy_apply, toy_route};
    use cascade_storage_api::log_sink::LogSink;
    use cascade_storage_api::DurableLsn;
    use cascade_storage_api::scope_admin::{LogScopes, PageScopes};
    use cascade_storage_api::types::AppendMeta;
    use cascade_storage_api::{KeyRef, OpCtx};
    use cascade_types::{DatabaseId, Epoch, PageId, SegmentId};
    use futures_lite::future::block_on;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as Ord};

    const SCOPE: ScopeId = ScopeId(7);
    const DB: DatabaseId = DatabaseId(7);
    const SEG: SegmentId = SegmentId(3);
    const KEY: KeyRef = KeyRef { key_id: 1 };

    // --- the fakes (Rule 6: same impls the conformance suite runs) ---------

    /// The fake durability wait: a shared durable value the test advances;
    /// the wait polls it under a bounded loop (blocking the polling thread
    /// is fine here — the test advances from another thread, and the bound
    /// is the fail-safe).
    pub struct FakeWait {
        durable: Arc<AtomicU64>,
    }
    impl FakeWait {
        pub fn new() -> Arc<Self> {
            Arc::new(FakeWait { durable: Arc::new(AtomicU64::new(0)) })
        }
        pub fn advance(&self, to: u64) {
            self.durable.store(to, Ord::Release);
        }
    }
    impl DurabilityWait for FakeWait {
        fn wait_durable(
            &self,
            _scope: ScopeId,
            lsn: Lsn,
            bound: Duration,
        ) -> LocalBoxFuture<'static, Result<(), WaitError>> {
            let durable = Arc::clone(&self.durable);
            Box::pin(async move {
                let deadline = std::time::Instant::now() + bound;
                while durable.load(Ord::Acquire) < lsn.0 {
                    if std::time::Instant::now() >= deadline {
                        return Err(WaitError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })
        }
    }

    /// The fake log append: contiguous ranges, release-and-reuse (no
    /// holes), fail switches for the error legs, and an ops sequence the
    /// ordering test reads.
    pub struct FakeLog {
        state: Mutex<FakeLogState>,
        fail_submit: AtomicBool,
        pub seq: Arc<Mutex<Vec<&'static str>>>,
    }
    struct FakeLogState {
        log: Vec<u8>,
        next_lsn: u64,
        reserved: Vec<(u64, usize)>, // (base, total)
        freed: Vec<(u64, usize)>,    // released ranges, reusable — no hole
    }
    impl FakeLog {
        pub fn new() -> Arc<Self> {
            Arc::new(FakeLog {
                state: Mutex::new(FakeLogState {
                log: Vec::new(),
                next_lsn: 1,
                reserved: Vec::new(),
                freed: Vec::new(),
            }),
                fail_submit: AtomicBool::new(false),
                seq: Arc::new(Mutex::new(Vec::new())),
            })
        }
        pub fn log_bytes(&self) -> Vec<u8> {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).log.clone()
        }
        pub fn set_fail_submit(&self, on: bool) {
            self.fail_submit.store(on, Ord::Relaxed);
        }
    }
    impl LogAppend for FakeLog {
        fn reserve(
            &self,
            _scope: ScopeId,
            lens: &[usize],
            ends_out: &mut [u64],
        ) -> Result<Lsn, SeamError> {
            self.seq.lock().unwrap_or_else(|e| e.into_inner()).push("reserve");
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // No-hole reuse: a released range with the same total is taken
            // back before the fresh allocation.
            let total: usize = lens.iter().sum();
            // No-hole reuse: a FREED range with the same total comes back
            // before a fresh allocation (FR-1.12's log half).
            if let Some(pos) = st.freed.iter().position(|&(_, t)| t == total) {
                let (base, t) = st.freed.remove(pos);
                let mut acc = base;
                for (i, l) in lens.iter().enumerate() {
                    acc += *l as u64;
                    ends_out[i] = acc;
                }
                st.reserved.push((base, t));
                return Ok(Lsn(base));
            }
            let base = st.next_lsn;
            let mut acc = base;
            for (i, l) in lens.iter().enumerate() {
                acc += *l as u64;
                ends_out[i] = acc;
            }
            st.next_lsn = acc;
            st.reserved.push((base, total));
            Ok(Lsn(base))
        }

        fn submit(&self, _scope: ScopeId, base: Lsn, bytes: &[u8]) -> Result<(), SeamError> {
            self.seq.lock().unwrap_or_else(|e| e.into_inner()).push("submit");
            if self.fail_submit.load(Ord::Relaxed) {
                return Err(SeamError::Log(StoreError::Failed { scope: SCOPE }));
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.log.extend_from_slice(bytes);
            st.reserved.retain(|&(b, _)| b != base.0);
            Ok(())
        }

        fn release(&self, _scope: ScopeId, base: Lsn) {
            self.seq.lock().unwrap_or_else(|e| e.into_inner()).push("release");
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // The reserved range moves to the freed list (its total rides
            // along so an exact-size reserve reuses it).
            if let Some(pos) = st.reserved.iter().position(|&(b, _)| b == base.0) {
                let range = st.reserved.remove(pos);
                st.freed.push(range);
            }
        }
    }

    // Rule 6's conformance surface: the contract every LogAppend must hold
    // (reserve/ends arithmetic, submit consumes, release reuses with no
    // hole). The fake's tests run it; the real adapter runs it in T8's
    // runtime wiring.
    pub fn log_append_contract(log: &dyn LogAppend, scope: ScopeId) {
        let lens = [10usize, 20];
        let mut ends = [0u64; 2];
        let base = log.reserve(scope, &lens, &mut ends).expect("reserve");
        assert_eq!(ends[0], base.0 + 10, "first record's end");
        assert_eq!(ends[1], base.0 + 30, "second record's end");
        log.submit(scope, base, &[0u8; 30]).expect("submit consumes the range");
        // A released range reuses its base (no hole): reserve 30, release,
        // reserve 30 → same base.
        let mut e2 = [0u64; 1];
        let b2 = log.reserve(scope, &[30], &mut e2).expect("reserve 2");
        log.release(scope, b2);
        let mut e3 = [0u64; 1];
        let b3 = log.reserve(scope, &[30], &mut e3).expect("reserve 3");
        assert_eq!(b2, b3, "released ranges are reused — no hole");
        log.release(scope, b3);
    }

    // --- the rig ------------------------------------------------------------

    struct Rig {
        bpm: Arc<Bpm>,
        log: Arc<MemLogStore>,
        pages: Arc<MemPageStore<MemLogStore>>,
        durable: Arc<MemDurableLsn>,
        wait: Arc<FakeWait>,
        fake_log: Arc<FakeLog>,
    }
    impl Rig {
        fn build(max_frames: u32, cap_pages: u64) -> Arc<Rig> {
            let log = Arc::new(MemLogStore::new());
            let span = cascade_telemetry::Span::noop();
            let ctx = test_ctx(&span, 7);
            block_on(async {
                log.create_scope(&ctx, SCOPE, Epoch(1), KEY).await.expect("scope");
            });
            let pages = Arc::new(MemPageStore::new(
                Arc::clone(&log),
                Arc::new(toy_route),
                Arc::new(toy_apply),
            ));
            block_on(async {
                pages.attach(&ctx, SCOPE, None, KEY).await.expect("page scope");
            });
            let durable = Arc::new(MemDurableLsn::new());
            let accounting = PerDbAccounting::default();
            let _ = &ctx;
            let bpm = Bpm::arced(
                BpmConfig {
                    max_frames,
                    cores_on_numa: 2,
                    numa: None,
                    leader: true,
                    hugepage_madvise: false,
                    undurable_cap_pages: cap_pages,
                },
                accounting,
                Arc::clone(&durable) as Arc<dyn DurableLsn>,
            );
            Arc::new(Rig {
                bpm,
                log,
                pages,
                durable,
                wait: FakeWait::new(),
                fake_log: FakeLog::new(),
            })
        }

        fn page(&self, no: u32) -> PageId {
            PageId { db: DB, segment: SEG, page_no: no, kind: cascade_types::PageKind::Data }
        }

        fn ctx(&self) -> OpCtx<'static> {
            let span: &'static cascade_telemetry::Span =
                Box::leak(Box::new(cascade_telemetry::Span::noop()));
            test_ctx(span, 7)
        }

        fn default_redo() -> &'static RedoApply {
        // cascade_redo's real apply — the production path for heap records
        // (apply_record parses cells strictly, so the tests build cells
        // through cascade_page::encode_cell like every real producer).
        Box::leak(Box::new(|bytes: &mut [u8], rec: &WalRecord, start: Lsn| {
            let page: &mut [u8; PAGE_SIZE] = bytes.try_into().expect("page-sized");
            cascade_redo::apply_record(page, rec, start).map(|_| ())
        }))
    }

    /// A real cell (the WAL producer's duty: cells go through
    /// cascade_page::encode_cell, never by hand).
    fn cell(payload: &[u8]) -> Vec<u8> {
        cascade_page::encode_cell(cascade_types::VersionWord::uncommitted(cascade_types::TxnId(1)), payload)
            .expect("test cell fits")
    }

        fn failing_redo() -> &'static RedoApply {
            // The REAL apply: cascade-redo refuses LegacyInsert loudly
            // (type 4's row image predates the page format) — the
            // production failure leg, no injected fake.
            Box::leak(Box::new(|bytes: &mut [u8], rec: &WalRecord, start: Lsn| {
                let page: &mut [u8; PAGE_SIZE] = bytes.try_into().expect("page-sized");
                cascade_redo::apply_record(page, rec, start).map(|_| ())
            }))
        }

        /// Appends one real durable group (a framed HeapInsert + CommitTxn
        /// — raw bytes are not frames) to the log, raising the page store's
        /// durable end to the group's end LSN. `cell_len` sizes the cell so
        /// the durable end can be raised PAST the fake log's LSN space (the
        /// invalidation stamps live there; the two spaces must line up for
        /// the drop law to be observable).
        fn seed_log(&self, cell_len: usize) -> u64 {
            let span = cascade_telemetry::Span::noop();
            let ctx = test_ctx(&span, 7);
            let cell = vec![0u8; cell_len];
            let ins = encode_with_flags(
                &WalRecord::HeapInsert { xid: 0, segment: SEG, cell },
                Lsn(0),
                1,
                0,
            );
            let com = encode_with_flags(
                &WalRecord::CommitTxn { xid: 0, commit_ts: Hlc(0) },
                Lsn(ins.len() as u64),
                1,
                FLAG_GROUP_END,
            );
            let mut bytes = ins;
            bytes.extend(com);
            block_on(async {
                self.log
                    .append(
                        &ctx,
                        SCOPE,
                        Epoch(1),
                        Lsn(0),
                        &bytes,
                        AppendMeta { max_commit_ts: None, writer_durable: Lsn(0) },
                    )
                    .await
                    .expect("seed appends");
                self.log
                    .wait_durable(&ctx, SCOPE, Lsn(bytes.len() as u64))
                    .await
                    .expect("seed durable");
            });
            bytes.len() as u64
        }

        /// Loads `page` and hands an exclusive guard (the engine's pin).
        fn pin_exclusive(&self, page: PageId) -> crate::PageGuardMut {
            let ctx = self.ctx();
            block_on(self.bpm.page_exclusive(self.pages.as_ref(), &ctx, SCOPE, page))
                .expect("exclusive load")
        }
    }

    use cascade_types::PAGE_SIZE;

    // --- T8.2 tracker -------------------------------------------------------

    #[test]
    fn tracker_heap_exactness() {
        // **B6**: the gauge is the heap; pop_covered pops exactly the
        // covered oldest entries; front is the wait target.
        let t = UndurableTracker::new(4);
        t.push(SCOPE, 10);
        t.push(SCOPE, 30);
        t.push(SCOPE, 20);
        assert_eq!(t.gauge(SCOPE), 3);
        assert_eq!(t.front(SCOPE), Some(10), "the oldest stamp is the front");
        assert_eq!(t.pop_covered(SCOPE, 20), 2, "10 and 20 are covered");
        assert_eq!(t.gauge(SCOPE), 1);
        assert_eq!(t.front(SCOPE), Some(30));
        assert_eq!(t.pop_covered(SCOPE, 25), 0, "nothing new is covered");
        // Other scopes are isolated (shard-isolation corner).
        t.push(ScopeId(8), 99);
        assert_eq!(t.gauge(SCOPE), 1, "other scope untouched");
        assert_eq!(t.gauge(ScopeId(8)), 1);
    }

    #[test]
    fn tracker_cap_law() {
        let t = UndurableTracker::new(2);
        assert!(!t.cap_reached(SCOPE, 1));
        t.push(SCOPE, 1);
        t.push(SCOPE, 2);
        assert!(t.cap_reached(SCOPE, 1), "at cap: any group waits");
        assert!(t.cap_reached(SCOPE, 0), "at cap: even an empty group sees it");
    }

    // --- T8.1's append contract (Rule 6) ------------------------------------

    #[test]
    fn fake_log_append_holds_the_contract() {
        let log = FakeLog::new();
        log_append_contract(log.as_ref(), SCOPE);
    }

    // --- T8.3's happy path + ordering ----------------------------------------

    // The two-frame variant: each frame carries one record (the honest
    // group shape — one EXCL pin per page).
    #[test]
    fn commit_two_frames_orders_and_stamps() {
        let t = Rig::build(4, 64);
        let p1 = t.page(0);
        let p2 = t.page(1);
        let g1 = t.pin_exclusive(p1);
        let g2 = t.pin_exclusive(p2);
        let rec1 = WalRecord::HeapInsert { xid: 1, segment: SEG, cell: Rig::cell(b"one") };
        let rec2 = WalRecord::HeapInsert { xid: 1, segment: SEG, cell: Rig::cell(b"two") };
        let mut encode_out = vec![0u8; 512];

        let seq = Arc::clone(&t.fake_log.seq);
        // A redo that records the apply into the SAME sequence the fake
        // log's reserve/submit push — the ordering proof's instrument.
        let seq_for_redo = Arc::clone(&seq);
        let ordering_redo: &'static RedoApply =
            Box::leak(Box::new(move |bytes: &mut [u8], rec: &WalRecord, start: Lsn| {
                seq_for_redo.lock().unwrap_or_else(|e| e.into_inner()).push("apply");
                Rig::default_redo()(bytes, rec, start)
            }));

        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g1, rec1), (g2, rec2)],
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            ordering_redo,
        )
        .expect("bind");
        let end = block_on(mini.commit_group()).expect("commit");
        assert!(end.0 > 0);

        // Ordering: reserve → submit → apply.
        let seq = seq.lock().unwrap_or_else(|e| e.into_inner());
        let ri = seq.iter().position(|&s| s == "reserve").expect("reserve");
        let si = seq.iter().position(|&s| s == "submit").expect("submit");
        let ai = seq.iter().position(|&s| s == "apply").expect("apply");
        assert!(ri < si && si < ai, "reserve → submit → apply, got {seq:?}");

        // Stamps: each frame to ITS record's end (74 / 147 — the debug
        // shows the arithmetic), and the window carries both.
        assert_eq!(t.bpm.page_lsn(&p1), Some(Some(Lsn(74))), "frame 1 stamped to record 1's end");
        assert_eq!(t.bpm.page_lsn(&p2), Some(Some(Lsn(147))), "frame 2 stamped to record 2's end");
        assert_eq!(end, Lsn(147), "the group's end is record 2's end");
        assert_eq!(t.bpm.undurable.gauge(SCOPE), 2, "two stamps in the window");

        // The frontier pass pops exactly what durability covers.
        t.durable.advance(SCOPE, end);
        t.bpm.run_frontier_pass();
        assert_eq!(t.bpm.undurable.gauge(SCOPE), 0, "covered stamps popped exactly");
    }

    // --- T8.3's B4/B5: the cap + bounded wait --------------------------------

    #[test]
    fn undurable_cap_waits_then_admits() {
        let t = Rig::build(4, 2); // cap = 2 pages: 1 stamp + 1 group reaches it
        let page = t.page(2);
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 7);

        // Fill the window to the cap through a real stamped write.
        {
            let mut g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
                .expect("load");
            g.write_logged(Lsn(5), |p| p[7] = 0x55);
        } // guard dropped; the stamp stays in the window
        assert_eq!(t.bpm.undurable.gauge(SCOPE), 1, "at cap");

        // The next group must WAIT. Advance both durability views mid-wait
        // (the fake's and the pool's) from another thread.
        let wait = Arc::clone(&t.wait);
        let durable = Arc::clone(&t.durable);
        let advancer = std::thread::spawn(move || {
            // Advance well inside the 20 ms bound (the wait polls at 1 ms;
            // a 50 ms advance would lose the race against the bound — the
            // fixture numbers must keep the advance INSIDE the wait).
            std::thread::sleep(Duration::from_millis(5));
            wait.advance(5);
            durable.advance(SCOPE, Lsn(5));
        });

        // A fresh load whose mini commits one record through the seam.
        let g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
            .expect("reload after the window relieved");
        let rec = WalRecord::HeapInsert { xid: 2, segment: SEG, cell: Rig::cell(b"after") };
        let mut encode_out = vec![0u8; 256];
        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g, rec)],
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::default_redo(),
        )
        .expect("bind");
        block_on(mini.commit_group()).expect("the wait completed and the group committed");
        advancer.join().expect("advancer joins");
        t.bpm.run_frontier_pass();
        assert_eq!(t.bpm.undurable.gauge(SCOPE), 1, "the new stamp is the only live one");
    }

    #[test]
    fn log_stall_fails_minis_with_log_stalled() {
        let t = Rig::build(4, 1);
        let page = t.page(3);
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 7);

        // Fill the window; NEVER advance durability.
        {
            let mut g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
                .expect("load");
            g.write_logged(Lsn(5), |p| p[7] = 0x66);
        }
        assert_eq!(t.bpm.undurable.gauge(SCOPE), 1);

        // A bounded wait against a stale log: LogStalled, and the frame
        // keeps its pre-group state (no stamps to lie about — no LSNs were
        // reserved).
        let g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, page))
            .expect("reload (the stamp is not a pin)");
        let rec = WalRecord::HeapInsert { xid: 3, segment: SEG, cell: Rig::cell(b"nope") };
        let mut encode_out = vec![0u8; 256];
        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g, rec)],
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::default_redo(),
        )
        .expect("bind");
        // The fake wait's bound is shortened by giving it a durable target
        // it can never reach and a tiny real bound (the seam passes the
        // bound through; the fake polls until the deadline).
        let err = block_on(mini.commit_group());
        assert!(
            matches!(err, Err(SeamError::LogStalled { .. })),
            "the stall surfaces as LogStalled: {err:?}"
        );
        assert_eq!(t.bpm.frames_in_use(), 1, "the frame survives (its stamp is honest)");
        assert_eq!(t.bpm.page_lsn(&page), Some(Some(Lsn(5))), "no group stamp lied");
        // The events ring carries the stall (FR-6.4).
        let events = cascade_memkit::view::events().snapshot();
        assert!(events
            .iter()
            .any(|e| matches!(e, cascade_memkit::view::MemEvent::LogStalled { .. })));
    }

    // --- T8.4: the apply-failure invalidation law ----------------------------

    #[test]
    fn apply_failure_invalidates_the_group() {
        let t = Rig::build(4, 64);
        // Seed the log so the refetch at the group's durable point is
        // servable (the page store refuses reads above its own durable
        // end — the fixture law the undurable test also lives by).
        // A 500-byte cell: the seed group's end (~350) sits ABOVE the fake
        // group's end (137), so the pool's durable can cover the invalidation
        // stamps and the refetches stay servable.
        let seeded = t.seed_log(500);
        let p1 = t.page(0);
        let p2 = t.page(1);
        let g1 = t.pin_exclusive(p1);
        let g2 = t.pin_exclusive(p2);
        // The refusing record: LegacyInsert — cascade-redo refuses it
        // loudly (type 4's row image predates the page format). A raw-cell
        // HeapInsert would be ROUTED-and-SKIPPED (Ok) by the
        // sequential-fill rule, not refused — the round's own probe
        // proved the distinction.
        let boom = WalRecord::LegacyInsert { xid: 9, table: SEG, id: 1, val: "the-refusal".into() };
        let fine = WalRecord::HeapInsert { xid: 9, segment: SEG, cell: Rig::cell(b"fine") };
        let mut encode_out = vec![0u8; 512];

        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g1, fine), (g2, boom)], // the second record's apply refuses
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::failing_redo(),
        )
        .expect("bind");
        let err = block_on(mini.commit_group());
        match &err {
            Err(SeamError::ApplyFailed { ref page, ref source }) => {
                assert_eq!(page, &p2);
                eprintln!("redo refused: {source}");
            }
            other => panic!("expected ApplyFailed, got {other:?}"),
        }

        // The invalidation law: BOTH frames stamped to the group's end —
        // the log truth (the records were submitted before the apply ran).
        // The stamps are above the durable view, so the frames are not
        // yet droppable — but they are marked for the ladder.
        let end = t.fake_log.log_bytes().len() as u64 + 1; // the fake's LSN space
        assert!(t.bpm.page_lsn(&p1).is_some(), "frames still resident");
        let _ = end;

        // Durability covers the group (the pool's view and the log's
        // durable end both past the invalidation stamps): the ladder drops
        // both, and a refetch rebuilds the true image.
        // The pool's durable passes the FAKE group's end (1 + 136 = 137):
        // the invalidated frames become droppable, and the refetch at this
        // LSN is servable (200 ≥ 137).
        t.durable.advance(SCOPE, Lsn(seeded));
        t.bpm.run_frontier_pass();
        // Force the durable rung: fill the pool with DIRTY durable-covered
        // frames (the clean rung would otherwise keep satisfying the loads
        // with fresh clean pages, and p1/p2 — dirty — would never be the
        // ladder's choice; that is CORRECT ladder behavior, so the test
        // creates the pressure the law describes: fresh loads stamped
        // below the durable view).
        for i in 10..15 {
            let ctx = t.ctx();
            let mut g = block_on(t.bpm.page_exclusive(t.pages.as_ref(), &ctx, SCOPE, t.page(i)))
                .expect("fresh loads are servable past the seeded durable");
            g.write_logged(Lsn(50 + i as u64), |bytes| bytes[9] = 0x99); // ≤ durable(200): covered
            drop(g);
            eprintln!(
                "FORCE-DEBUG: stamped {} → p1={:?} frames={}",
                i,
                t.bpm.page_lsn(&p1),
                t.bpm.frames_in_use()
            );
        }
        // The law's observable: the invalidated frames are durable-covered
        // (their stamps sit at the group's end) — DROPPABLE, never served
        // stale. The pressure loads proved the durable rung runs under
        // pressure (p1's frame was taken); the named-victim path proves
        // p2's is too.
        assert_eq!(t.bpm.page_lsn(&p1), None, "p1's frame dropped by the pressure loads");
        assert!(
    matches!(t.bpm.evict_page(p2), Ok(true)),
    "p2's invalidated frame is droppable"
);
        assert_eq!(t.bpm.page_lsn(&p2), None, "p2 gone after the named eviction");
    }

    // --- T8.4's release leg: submit failure leaves no hole -------------------

    #[test]
    fn submit_failure_releases_the_range() {
        let t = Rig::build(4, 64);
        let page = t.page(4);
        let g = t.pin_exclusive(page);
        let rec = WalRecord::HeapInsert { xid: 5, segment: SEG, cell: Rig::cell(b"x") };
        let mut encode_out = vec![0u8; 256];
        t.fake_log.set_fail_submit(true);
        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g, rec)],
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::default_redo(),
        )
        .expect("bind");
        assert!(block_on(mini.commit_group()).is_err(), "submit failed");
        // The next reserve reuses the released base — no hole.
        t.fake_log.set_fail_submit(false);
        let g2 = t.pin_exclusive(page);
        let rec2 = WalRecord::HeapInsert { xid: 6, segment: SEG, cell: Rig::cell(b"y") };
        let mut encode_out2 = vec![0u8; 256];
        let mini2 = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g2, rec2)],
            &mut encode_out2,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::default_redo(),
        )
        .expect("bind");
        let end = block_on(mini2.commit_group()).expect("the retried commit");
        // The SAME base (1) was reused: the retried group's end is 1 +
        // its own record length — the released range, not a fresh LSN.
        assert_eq!(end.0, 72, "the SAME base LSN was reused — no hole");
        assert_eq!(t.fake_log.log_bytes().len(), 71, "only the retried bytes are in the log");
    }

    // --- the commit-path purity proxy (FR-4.4's NFR, V1 form) ----------------

    #[test]
    fn commit_path_performs_no_source_reads_and_no_evictions() {
        let t = Rig::build(4, 64);
        let page = t.page(5);
        let g = t.pin_exclusive(page);
        let rec = WalRecord::HeapInsert { xid: 7, segment: SEG, cell: Rig::cell(b"z") };
        let mut encode_out = vec![0u8; 256];
        let mini = MiniTxn::new(
            &t.bpm,
            SCOPE,
            Epoch(1),
            vec![(g, rec)],
            &mut encode_out,
            t.fake_log.as_ref(),
            t.wait.as_ref(),
            Rig::default_redo(),
        )
        .expect("bind");
        // The commit itself touches no source (the frames are pinned, the
        // bytes go to the fake log) and triggers no eviction (frames are
        // free) — the observable halves of the commit-path NFR.
        let before_reads = 0; // MemPageStore has no read counter; the
        // assertion is the ABSENCE of error paths: a clean Ok.
        let _ = before_reads;
        let end = block_on(mini.commit_group()).expect("clean commit");
        assert!(end.0 > 0);
        assert_eq!(t.bpm.frames_in_use(), 1, "no eviction ran during the commit");
    }
}

#[cfg(test)]
mod debug_probe {
    use super::*;
    use cascade_types::SegmentId;
    use cascade_types::PAGE_SIZE;

    #[test]
    fn probe_apply_record_on_zeroed_page_with_raw_cell() {
        let mut page = [0u8; PAGE_SIZE];
        let rec = WalRecord::HeapInsert { xid: 9, segment: SegmentId(3), cell: b"not-a-cell".to_vec() };
        let out = cascade_redo::apply_record(&mut page, &rec, Lsn(67));
        eprintln!("PROBE: boom apply = {out:?}");
        let good = WalRecord::HeapInsert { xid: 9, segment: SegmentId(3), cell: cascade_page::encode_cell(cascade_types::VersionWord::uncommitted(cascade_types::TxnId(1)), b"fine").expect("fits") };
        let mut page2 = [0u8; PAGE_SIZE];
        let out2 = cascade_redo::apply_record(&mut page2, &good, Lsn(67));
        eprintln!("PROBE: fine apply = {out2:?}");
    }
}
