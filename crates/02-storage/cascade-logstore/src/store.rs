//! The log store over a [`BlockDevice`] (§5): shared segment files of
//! 4 KiB-aligned flush frames, epochs fenced through durable control
//! extents, retention holders, and the §5.7 recovery scan that tells a
//! torn flush from synced-then-damaged corruption.
//!
//! M4 slice 3 shape: the flush is inline — **waiting is what triggers a
//! flush** (§4.3), so `wait_durable` plans a frame with the DRR planner,
//! writes it, syncs it, and advances the per-scope durable LSNs on the
//! calling task. The per-stream flusher task (§5.4's production shape,
//! group-commit window included) is a later slice; the contract law the
//! suites pin — contiguity, framing, S16 group ends, fencing-before-
//! idempotence, S19 blast radius, retention — is identical either way.
//! Segment reuse (§5.6) and the bounded recent-log cache (§5.3: this
//! slice keeps an unbounded tail cache, which the idempotence law's
//! durable-overlap check reads) are the later slices.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::Ordering;

use std::task::Waker;
use std::task::Poll;

use crate::drr::{plan_flush, PendingGroup, ScopeQueue};
use cascade_storage_api::fake::test_ctx;
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::{LogSource, LogSubscription};
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{
    BlockDevice, BlockHandle, FileName, IoError, KeyRef, LogChunk, OpCtx,
    RetentionHolder, StoreError,
};
use cascade_storage_api::{CorruptionSite, HolderReport};
use cascade_types::{Epoch, Hlc, Lsn, ScopeId};
use cascade_wal_format::walk;

use crate::frame::{self, Extent, ExtentKind, FrameHeader, FRAME_HEADER_LEN, PAD};
use crate::manifest::{self, ExtentRun, Manifest, StreamPosition};

use cascade_rt_api::Rt;

/// 64 MiB — the segment size (§5.2; a starting value, §11 item 5).
const SEGMENT_SIZE: u64 = 64 * 1024 * 1024;
/// DRR quantum (§5.4, default 64 KiB).
const QUANTUM: usize = 64 * 1024;
/// Frame size cap (§5.4, default 1 MiB).
const FRAME_CAP: usize = 1024 * 1024;
/// The stream every scope shares in slice 3 (§5.4: heavy scopes can be
/// moved to their own stream later).
const STREAM: u32 = 0;
const MANIFEST_NAME: &str = "MANIFEST";

/// The recent-log cache's default cap (§5.3: "the last few megabytes").
/// The cache is a pure optimization — the re-send identity check (§4.3
/// promise 3) verifies evicted regions against the device through the
/// extent index, so the cap bounds memory, never the law.
pub const DEFAULT_CACHE_CAP: usize = 16 * 1024 * 1024;

/// Store tuning (§5.3/§5.2 starting values, §11 item 5). `LogStore::open`
/// applies the defaults; `open_with` overrides them (tests tune the
/// segment size and the cache cap down).
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// The per-scope recent-log cache's byte cap (§5.3). Oldest bytes
    /// trim first once the cap is crossed; the re-send identity check
    /// falls back to device reads for what it trimmed.
    pub cache_cap: usize,
    /// The segment file size (§5.2, default 64 MiB).
    pub segment_size: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config { cache_cap: DEFAULT_CACHE_CAP, segment_size: SEGMENT_SIZE }
    }
}

/// Control-op kinds (the control extent payload, §5.2): 21 bytes each —
/// kind, scope, epoch, key id. Control extents are what make fencing and
/// scope lifecycle durable (§4.3 promise 1: `open_writer` returns only
/// after its control extent's frame is synced).
const CTRL_CREATE: u8 = 0;
const CTRL_EPOCH: u8 = 1;
const CTRL_DROP: u8 = 2;

#[derive(Debug, Clone)]
struct ControlOp {
    kind: u8,
    scope: ScopeId,
    epoch: Epoch,
    key_id: u64,
}

impl ControlOp {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(21);
        b.push(self.kind);
        b.extend_from_slice(&self.scope.0.to_le_bytes());
        b.extend_from_slice(&self.epoch.0.to_le_bytes());
        b.extend_from_slice(&(self.key_id as u32).to_le_bytes());
        b
    }
    fn decode(bytes: &[u8]) -> Result<ControlOp, StoreError> {
        if bytes.len() != 21 {
            return Err(StoreError::Corruption {
                what: CorruptionSite::Manifest,
            });
        }
        Ok(ControlOp {
            kind: bytes[0],
            scope: ScopeId(u64::from_le_bytes(bytes[1..9].try_into().expect("8"))),
            epoch: Epoch(u64::from_le_bytes(bytes[9..17].try_into().expect("8"))),
            key_id: u32::from_le_bytes(bytes[17..21].try_into().expect("4")) as u64,
        })
    }
}

#[derive(Clone)]
struct AppendSpan {
    start: Lsn,
    #[allow(dead_code)] // the span's reach; read with the time index (§4.4)
    len: usize,
    max_commit_ts: Option<Hlc>,
}

#[derive(Clone)]
struct ScopeState {
    epoch: Epoch,
    durable: Lsn,
    /// End of staged+flushed bytes — the contiguity frontier (§4.3
    /// promise 2's `expected`).
    appended: Lsn,
    staged: VecDeque<PendingGroup>,
    /// Groups taken by a flush whose frame is in I/O (planned but not
    /// published): the re-send identity check (§4.3 promise 3) reads
    /// them — a retry landing on an in-flight region must still be
    /// verifiable as identical, or it would be refused as Conflict.
    /// Cleared at publish; discarded with everything else at fail_frame.
    in_flight: Vec<PendingGroup>,
    deficit: usize,
    waiters: crate::pending::WaiterList<Lsn>,
    holders: HashMap<RetentionHolder, Lsn>,
    /// The extent index: located LSN ranges (§5.3), rebuilt by the scan.
    runs: Vec<ExtentRun>,
    spans: Vec<AppendSpan>,
    /// The recent-log tail (§5.3): the last flushed bytes, from
    /// `cache_from` to `durable`. Slice 3 keeps it unbounded — the trim
    /// is a §5.3 later slice.
    cache: Vec<u8>,
    cache_from: Lsn,
    failed: bool,
    dropped: bool,
    key_id: u64,
}

impl Default for ScopeState {
    fn default() -> Self {
        ScopeState {
            epoch: Epoch::FIRST,
            durable: Lsn(0),
            appended: Lsn(0),
            staged: VecDeque::new(),
            in_flight: Vec::new(),
            deficit: 0,
            waiters: crate::pending::WaiterList::new(),
            holders: HashMap::new(),
            runs: Vec::new(),
            spans: Vec::new(),
            cache: Vec::new(),
            cache_from: Lsn(0),
            failed: false,
            dropped: false,
            key_id: 0,
        }
    }
}

/// What a reader needs of a scope: enough to serve a range, and small.
///
/// `read_log` and subscriptions used to clone the whole `ScopeState`,
/// which holds the extent index and the recent-log cache — unbounded in
/// this slice, so the whole log. Every read then cost time proportional to
/// the log's size so far, and a reader catching up (the page store) paid
/// it once per chunk: quadratic. A view copies only the index entries that
/// can overlap the range being read.
#[derive(Clone)]
struct ReadView {
    floor: Lsn,
    durable: Lsn,
    /// The runs that end after the reader's starting point, in LSN order.
    runs: Vec<ExtentRun>,
}

impl ScopeState {
    /// The reader's view of this scope from `from`.
    fn view(&self, from: Lsn) -> ReadView {
        // Runs are appended in LSN order, at publish and at recovery, so
        // their ends are increasing: everything up to the first run that
        // ends after `from` cannot overlap the range.
        let first = self
            .runs
            .partition_point(|r| r.lsn_end.0 <= from.0);
        ReadView {
            floor: floor_of(self),
            durable: self.durable,
            runs: self.runs[first..].to_vec(),
        }
    }
}

#[derive(Clone)]
struct StreamState {
    pos: StreamPosition,
    cur_segment: u64,
    write_offset: u64,
    next_frame_seq: u64,
    /// The last segment whose directory entry was namespace-synced (§4.8:
    /// a fresh file's fdatasync does not persist its directory entry).
    ns_synced_segment: Option<u64>,
    /// Segments whose every extent is below the retained floor (or whose
    /// scope is gone), with a durable manifest no longer referencing
    /// them, and no read in flight (§5.6) — candidates for reuse at the
    /// next roll. In-memory bookkeeping: a crash rebuilds it by the same
    /// detection, and a rename that turns out missing (the rename never
    /// persisted) is tolerated at roll time with a fresh segment.
    retired: Vec<u64>,
}

struct Inner {
    incarnation: u64,
    next_scope_id: u64,
    clean_shutdown: bool,
    config: Config,
    streams: HashMap<u32, StreamState>,
    scopes: HashMap<ScopeId, ScopeState>,
    staged_controls: Vec<ControlOp>,
    /// Sequence numbers for control ops: the last one staged, and the
    /// last one carried by a published frame. `open_writer`, create and
    /// drop wait until theirs is published (§4.3 promise 1: the fence is
    /// written only after any frame already in flight has completed).
    controls_staged: u64,
    controls_published: u64,
    /// Bumped every time flush leadership is released — after a publish,
    /// a failure, or a leader that found nothing to do. A task that lost
    /// the leadership race waits for this to move instead of spinning.
    flush_gen: u64,
    gen_waiters: crate::pending::WaiterList<u64>,
    /// S19 / §4.3 promise 7: a frame failed. Every scope on the stream is
    /// failed; nothing is written until a new `open_writer` has made the
    /// stream recoverable again (`recover_stream`).
    stream_failed: bool,
    /// Per-segment in-flight read counts (§5.6): a segment is never
    /// reused while a reader holds it.
    readers: HashMap<u64, u32>,
}

/// The log store (§5): one instance per process (single server) or per
/// replica (managed service), `Send + Sync`, shared by every core.
pub struct LogStore<D: BlockDevice + 'static> {
    dev: Arc<D>,
    inner: Mutex<Inner>,
    /// Flush leadership (§5.4 item 4): at most one frame composed-to-
    /// published per stream at a time.
    flush_leader: std::sync::atomic::AtomicBool,
    /// A background flusher task owns the flushing (§5.4's production
    /// shape, started by [`LogStore::start_flusher`]): `flush_until`
    /// parks instead of inline-flushing, and durability advances within
    /// the flusher's window with no waiter at all.
    flusher_running: std::sync::atomic::AtomicBool,
    /// This store's own handle, for subscriptions (which must outlive
    /// the `&self` that spawned them) and the flusher task.
    me: OnceLock<std::sync::Weak<LogStore<D>>>,
}

impl<D: BlockDevice + 'static> LogStore<D> {
    /// Opens the store with the defaults (§5.2/§5.3 starting values).
    pub async fn open(dev: Arc<D>) -> Result<Arc<Self>, StoreError> {
        Self::open_with(dev, Config::default()).await
    }

    /// Opens the store with explicit tuning.
    pub async fn open_with(dev: Arc<D>, config: Config) -> Result<Arc<Self>, StoreError> {
        let local = dev.local();
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(cascade_storage_api::TenantContext::for_database(cascade_types::DatabaseId(0)), &span);

        let manifest_bytes = match read_file(&*local, &ctx, MANIFEST_NAME).await? {
            Some(padded) => {
                // The file is length-prefixed (the O_DIRECT pad would
                // otherwise shift the CRC trailer on read-back).
                if padded.len() < 4 {
                    return Err(StoreError::Corruption {
                        what: CorruptionSite::Manifest,
                    });
                }
                let body_len =
                    u32::from_le_bytes(padded[..4].try_into().expect("4")) as usize;
                if padded.len() < 4 + body_len {
                    return Err(StoreError::Corruption {
                        what: CorruptionSite::Manifest,
                    });
                }
                manifest::decode(&padded[4..4 + body_len]).map_err(|_| {
                    StoreError::Corruption {
                        what: CorruptionSite::Manifest,
                    }
                })?
            }
            None => Manifest {
                incarnation: 0,
                next_scope_id: 1,
                clean_shutdown: false,
                streams: vec![StreamPosition {
                    stream: STREAM,
                    next_segment_seq: 0,
                    scan_segment_seq: 0,
                    scan_frame_seq: 0,
                    scan_offset: 0,
                }],
                scopes: vec![],
            },
        };
        // §5.7: a clean shutdown recorded its exact end — any bad frame
        // BEFORE that end is corruption, never a truncatable torn flush.
        // Captured (Copy values) before the move into bump.
        let clean_end: Option<(u64, u64)> = if manifest_bytes.clean_shutdown {
            manifest_bytes
                .streams
                .iter()
                .find(|s| s.stream == STREAM)
                .map(|s| (s.scan_segment_seq, s.scan_offset))
        } else {
            None
        };
        let mut m = manifest::bump_incarnation(manifest_bytes);

        if m.streams.iter().all(|s| s.stream != STREAM) {
            m.streams.push(StreamPosition {
                stream: STREAM,
                next_segment_seq: 0,
                scan_segment_seq: 0,
                scan_frame_seq: 0,
                scan_offset: 0,
            });
        }

        let mut inner = Inner {
            incarnation: m.incarnation,
            next_scope_id: m.next_scope_id,
            clean_shutdown: false,
            config,
            streams: HashMap::new(),
            scopes: HashMap::new(),
            staged_controls: Vec::new(),
            controls_staged: 0,
            controls_published: 0,
            flush_gen: 0,
            gen_waiters: crate::pending::WaiterList::new(),
            stream_failed: false,
            readers: HashMap::new(),
        };
        // Manifest scopes seed the FULL record — the manifest was written
        // from durable state, so its durable/appended/index are the truth
        // the scan extends (never lowers): a manifest whose scan position
        // is already at the end has nothing to replay, and its numbers
        // must survive the open.
        for rec in &m.scopes {
            inner.scopes.insert(
                rec.scope,
                ScopeState {
                    epoch: rec.epoch,
                    key_id: rec.key_id,
                    durable: rec.durable,
                    appended: rec.durable,
                    runs: rec.runs.clone(),
                    cache_from: rec.durable,
                    holders: rec.holders.iter().map(|(h, l)| (*h, *l)).collect(),
                    spans: rec
                        .spans
                        .iter()
                        .map(|(start, ts)| AppendSpan {
                            start: *start,
                            len: 0,
                            max_commit_ts: *ts,
                        })
                        .collect(),
                    ..ScopeState::default()
                },
            );
        }

        let seed_pos = m
            .streams
            .iter()
            .find(|s| s.stream == STREAM)
            .cloned()
            .expect("seeded above");
        inner.streams.insert(
            STREAM,
            StreamState {
                pos: seed_pos.clone(),
                cur_segment: seed_pos.scan_segment_seq,
                write_offset: seed_pos.scan_offset,
                next_frame_seq: seed_pos.scan_frame_seq,
                ns_synced_segment: None,
                retired: Vec::new(),
            },
        );
        scan_stream(
            &*local,
            &ctx,
            &mut inner,
            &seed_pos,
            clean_end,
            config.segment_size,
        )
        .await?;
        // §5.6 detection runs at open too: the scan rebuilt the live
        // runs, so segments below the write head with no live extents are
        // reusable — and the manifest `open` writes just afterwards is
        // exactly the durable manifest that no longer references them.
        {
            let newly = detect_retired(&inner);
            let s = inner.streams.get_mut(&STREAM).expect("stream seeded");
            s.retired = newly;
        }

        inner.incarnation = m.incarnation;
        let store = Arc::new(LogStore {
            dev,
            inner: Mutex::new(inner),
            me: OnceLock::new(),
            flush_leader: std::sync::atomic::AtomicBool::new(false),
            flusher_running: std::sync::atomic::AtomicBool::new(false),
        });
        let _ = store.me.set(Arc::downgrade(&store));
        store.write_manifest().await?;
        Ok(store)
    }

    /// Clean shutdown (§5.7): the manifest records the exact end, so any
    /// bad frame before it is corruption, never a torn flush.
    pub fn mark_clean_shutdown(&self) {
        let mut inner = self.inner.lock().expect("store lock");
        inner.clean_shutdown = true;
    }

    /// Writes the manifest atomically: write → sync → rename →
    /// sync_namespace (§4.8; Appendix C item 11's order). The stream's
    /// scan position moves to the write head, so recovery resumes there.
    async fn write_manifest(&self) -> Result<(), StoreError> {
        let manifest = {
            let inner = self.inner.lock().expect("store lock");
            let streams: Vec<StreamPosition> = inner
                .streams
                .values()
                .map(|s| StreamPosition {
                    stream: s.pos.stream,
                    next_segment_seq: s.pos.next_segment_seq,
                    scan_segment_seq: s.cur_segment,
                    scan_frame_seq: s.next_frame_seq,
                    scan_offset: s.write_offset,
                })
                .collect();
            Manifest {
                incarnation: inner.incarnation,
                next_scope_id: inner.next_scope_id,
                clean_shutdown: inner.clean_shutdown,
                streams,
                scopes: inner
                    .scopes
                    .iter()
                    .map(|(id, s)| manifest::ScopeRecord {
                        scope: *id,
                        epoch: s.epoch,
                        key_id: s.key_id,
                        durable: s.durable,
                        holders: s.holders.iter().map(|(h, l)| (*h, *l)).collect(),
                        runs: s.runs.clone(),
                        spans: s
                            .spans
                            .iter()
                            .map(|sp| (sp.start, sp.max_commit_ts))
                            .collect(),
                    })
                    .collect(),
            }
        };
        let local = self.dev.local();
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(cascade_storage_api::TenantContext::for_database(cascade_types::DatabaseId(0)), &span);
        let body = manifest::encode(&manifest);
        let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&body);
        // A leftover temp file may be one whose sync failed (S19 poisons
        // it for good); removing it first gives this write a fresh file,
        // so one failed manifest sync does not wedge every later one.
        let _ = local.remove(&ctx, &FileName("MANIFEST.tmp".into())).await;
        write_file(&*local, &ctx, "MANIFEST.tmp", &bytes).await?;
        local
            .rename(&ctx, &FileName("MANIFEST.tmp".into()), &FileName(MANIFEST_NAME.into()))
            .await
            .map_err(|e| StoreError::Io(e.0))?;
        local.sync_namespace().await.map_err(|e| StoreError::Io(e.0))?;
        Ok(())
    }

    /// Starts the per-stream flusher task (§5.4's production shape) on
    /// `rt` — the injected runtime, so the store never spawns a thread or
    /// picks a core itself (Rule 4). Every `window`, the task drains
    /// whatever is staged into one frame: a commit's durability then
    /// advances without any waiter of its own, and a waiter's park is
    /// bounded by the window — the group-commit delay (§5.4 item 5).
    ///
    /// While a flusher runs, `flush_until` stops inline-flushing (the
    /// background task owns the flushing; ownership is what makes the
    /// window the latency bound) — the store's own control-op flushes
    /// (`open_writer`, `create_scope`, `drop_scope`) stay synchronous,
    /// because their durability is their contract (§4.3 promise 1).
    ///
    /// The task holds the store through a `Weak`: the last strong handle
    /// dropping ends the task on its next wake. Fire-and-forget per the
    /// `Rt` contract; nothing here joins it.
    pub fn start_flusher(&self, rt: Arc<dyn Rt>, window: std::time::Duration) {
        self.flusher_running.store(true, Ordering::Release);
        let weak = self
            .me
            .get()
            .expect("start_flusher on a live store")
            .clone();
        let rt_for_task = Arc::clone(&rt);
        let task: cascade_types::LocalBoxFuture<'static, ()> = Box::pin(async move {
            let rt = rt_for_task;
            loop {
                let Some(store) = weak.upgrade() else {
                    return; // the store is gone; so is this task
                };
                rt.sleep(window).await;
                if store.anything_staged() {
                    // A failed frame has already failed its scopes (S19):
                    // appends refuse, waiters wake, and nothing is staged —
                    // the loop keeps ticking harmlessly until the store is
                    // reopened. Never propagate: a dead flusher task would
                    // strand every future waiter with no inline fallback.
                    if let Err(_e) = store.flush_some().await {
                        cascade_telemetry::log(
                            cascade_telemetry::Level::Warn,
                            "logstore_flusher_frame_failed",
                            &[],
                        );
                    }
                }
                drop(store);
            }
        });
        rt.spawn_local(task);
    }

    /// Whether any work is waiting to be flushed (record groups or
    /// control ops) — the flusher's tick predicate.
    fn anything_staged(&self) -> bool {
        let inner = self.inner.lock().expect("store lock");
        !inner.staged_controls.is_empty()
            || inner.scopes.values().any(|s| !s.staged.is_empty())
    }

    /// Builds and persists one frame from the staged queues (inline flush,
    /// §4.3: waiting triggers it). Gated by a flush leadership CAS (§5.4
    /// item 4: at most one frame written but not yet synced per stream) —
    /// a concurrent caller yields immediately; its `flush_until` loop
    /// retries after the leader publishes.
    async fn flush_some(&self) -> Result<(), StoreError> {
        if self
            .flush_leader
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(()); // another flush is in flight; it will cover us
        }
        // Drop-guard release: the flag clears on EVERY exit from this
        // future — return, error, or panic unwind through the await —
        // so leadership can never wedge. The flag clears FIRST, then the
        // generation moves and every parked task wakes: a woken task that
        // retries finds leadership free, and a task that checked the
        // generation before the bump is registered and gets the wake.
        struct Leader<'a, D: BlockDevice + 'static>(&'a LogStore<D>);
        impl<D: BlockDevice + 'static> Drop for Leader<'_, D> {
            fn drop(&mut self) {
                self.0.flush_leader.store(false, Ordering::Release);
                let wakers: Vec<Waker> = {
                    let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.flush_gen += 1;
                    let mut w: Vec<Waker> =
                        inner.gen_waiters.take_all().into_iter().map(|(_, w)| w).collect();
                    for s in inner.scopes.values_mut() {
                        w.extend(s.waiters.take_all().into_iter().map(|(_, w)| w));
                    }
                    w
                };
                for w in wakers {
                    w.wake();
                }
            }
        }
        let _leader = Leader(self);
        self.flush_some_inner().await
    }

    /// Builds and persists one frame from the staged queues (inline flush,
    /// §4.3: waiting triggers it). Plans with DRR, composes record extents
    /// plus any staged control ops, writes + syncs, then advances the
    /// per-scope durable LSNs and wakes waiters.
    async fn flush_some_inner(&self) -> Result<(), StoreError> {
        // 1. Plan under the lock; take the staged groups out.
        struct Planned {
            scope: ScopeId,
            groups: Vec<PendingGroup>,
            epoch: Epoch,
            durable_to: Lsn,
        }
        let (planned, controls, st, st_incarnation, controls_through) = {
            let mut inner = self.inner.lock().expect("store lock");
            if inner.stream_failed {
                // Nothing is written on a failed stream (S19) until a
                // writer reopens it through `recover_stream`.
                return Ok(());
            }
            if inner.staged_controls.is_empty()
                && inner.scopes.values().all(|s| s.staged.is_empty())
            {
                return Ok(());
            }
            let controls = std::mem::take(&mut inner.staged_controls);
            let controls_through = inner.controls_staged;
            let mut views: Vec<ScopeQueue> = Vec::new();
            let mut indexes: Vec<ScopeId> = Vec::new();
            for (id, s) in inner.scopes.iter_mut() {
                if !s.staged.is_empty() {
                    indexes.push(*id);
                    views.push(ScopeQueue {
                        scope: *id,
                        epoch: s.epoch,
                        groups: std::mem::take(&mut s.staged),
                        deficit: s.deficit,
                        has_waiter: !s.waiters.is_empty(),
                    });
                }
            }
            let mut plan = plan_flush(&mut views, QUANTUM, FRAME_CAP);
            // A group over one quantum waits for its deficit to grow
            // across flushes (§5.4 item 3) — but a flush that plans
            // nothing while such a group is staged would only fail its
            // waiters. Run more DRR rounds within this flush until some
            // group fits; every staged group is at most the frame cap
            // (`check_group_sizes`), so this ends within cap/quantum
            // rounds, and round robin across scopes is unchanged.
            let mut rounds = 0usize;
            while plan.is_empty()
                && rounds <= FRAME_CAP / QUANTUM
                && views
                    .iter()
                    .any(|q| q.groups.front().is_some_and(|g| g.bytes.len() <= FRAME_CAP))
            {
                plan = plan_flush(&mut views, QUANTUM, FRAME_CAP);
                rounds += 1;
            }
            // The planned groups leave `staged` for the frame's I/O, but
            // they stay visible as IN FLIGHT: the re-send identity check
            // reads them until the publish (or the failure) clears them.
            for (i, id) in indexes.iter().enumerate() {
                let s = inner.scopes.get_mut(id).expect("came from scopes");
                s.staged = std::mem::take(&mut views[i].groups);
                s.deficit = views[i].deficit;
            }
            for (scope, groups) in &plan {
                if let Some(s) = inner.scopes.get_mut(scope) {
                    s.in_flight.extend(groups.iter().cloned());
                }
            }
            if plan.is_empty() && controls.is_empty() {
                if let Some(oldest) = indexes.first() {
                    // Bytes are staged but nothing is plannable: a group
                    // exceeds the frame cap (the writer's §5.4 contract) —
                    // fail the oldest stalled scope loudly rather than hang
                    // its waiters forever.
                    return Err(StoreError::Failed { scope: *oldest });
                }
                // Nothing staged anywhere: nothing to flush.
                return Ok(());
            }
            let st = inner.streams.get(&STREAM).expect("stream seeded").clone();
            let st_incarnation = inner.incarnation;
            let mut planned = Vec::new();
            for (scope, groups) in plan {
                let s = inner.scopes.get(&scope).expect("planned from scopes");
                let durable_to = groups
                    .last()
                    .map(|g| g.end_lsn)
                    .expect("plan never returns empty group lists");
                planned.push(Planned {
                    scope,
                    groups,
                    epoch: s.epoch,
                    durable_to,
                });
            }
            (planned, controls, st, st_incarnation, controls_through)
        };

        // 2. Compose the frame (pure).
        let mut extents: Vec<Extent> = Vec::new();
        for p in &planned {
            let mut bytes = Vec::new();
            let mut start = Lsn(0);
            for (i, g) in p.groups.iter().enumerate() {
                if i == 0 {
                    start = Lsn(g.end_lsn.0 - g.bytes.len() as u64);
                }
                bytes.extend_from_slice(&g.bytes);
            }
            extents.push(Extent {
                scope: p.scope,
                epoch: p.epoch,
                start_lsn: start,
                key_version: 0, // plaintext until real sealing (§7 plumbing)
                kind: ExtentKind::Records,
                bytes,
            });
        }
        for c in &controls {
            extents.push(Extent {
                scope: c.scope,
                epoch: c.epoch,
                start_lsn: Lsn(0),
                key_version: 0,
                kind: ExtentKind::Control,
                bytes: c.encode(),
            });
        }
        let mut frame_scope_ids: Vec<ScopeId> = planned.iter().map(|p| p.scope).collect();
        for c in &controls {
            if !frame_scope_ids.contains(&c.scope) {
                frame_scope_ids.push(c.scope);
            }
        }

        // Roll the segment when this frame would not fit (§5.2) —
        // preferring the OLDEST retired segment (§5.6: reuse renames the
        // oldest free segment to the next sequence number and keeps its
        // preallocation). Decision under the lock; the rename is I/O and
        // runs outside it; the publish applies the roll. THE DECISION
        // COMES FIRST: the header below must carry the segment the frame
        // will actually land in — a header naming the old segment in the
        // new segment's file is exactly the stale-frame shape recovery
        // is built to DISCARD, which would discard acked data. (Found by
        // the reuse tests: no slice-3 test ever rolled a segment, so the
        // header/segment mismatch rolled with it.)
        enum Roll {
            Stay,
            Fresh,
            Reuse { from: u64, to: u64 },
        }
        let frame_len = frame::encode_frame(
            &FrameHeader {
                stream: STREAM,
                segment_seq: st.cur_segment,
                frame_seq: st.next_frame_seq,
                incarnation: st_incarnation,
                payload_len: 0, // length probe only
                extent_count: extents.len() as u32,
            },
            &extents,
        )
        .len();
        let (seg_seq, offset, frame_seq, roll) = {
            let inner = self.inner.lock().expect("store lock");
            let seg_size = inner.config.segment_size;
            let s = inner.streams.get(&STREAM).expect("stream");
            let (cur, write_offset, next_frame_seq, next_segment_seq) = (
                s.cur_segment,
                s.write_offset,
                s.next_frame_seq,
                s.pos.next_segment_seq,
            );
            let retired: Vec<u64> = s.retired.clone();
            if write_offset + frame_len as u64 > seg_size {
                // §5.6: a retired segment is reusable only when no read of
                // it is still in flight (the per-segment reader count) — a
                // rename under a reader would yank the file out from under
                // its open handle. The oldest UNREAD retired segment goes.
                let consume = retired
                    .iter()
                    .find(|seq| inner.readers.get(seq).copied().unwrap_or(0) == 0)
                    .copied();
                match consume {
                    Some(from) => (next_segment_seq, 0u64, next_frame_seq, Roll::Reuse { from, to: next_segment_seq }),
                    None => (next_segment_seq, 0u64, next_frame_seq, Roll::Fresh),
                }
            } else {
                (cur, write_offset, next_frame_seq, Roll::Stay)
            }
        };
        // 2b. The reuse rename (§5.6) — I/O, no lock held. A rename whose
        // source has vanished (a crash undid it, or the entry is stale
        // bookkeeping) is tolerated with a fresh segment; any other
        // failure fails the frame like a write would.
        let roll = match roll {
            Roll::Reuse { from, to } => {
                let local = self.dev.local();
                let span = cascade_telemetry::Span::noop();
                let ctx = OpCtx::new(
                    cascade_storage_api::TenantContext::for_database(cascade_types::DatabaseId(0)),
                    &span,
                );
                match local
                    .rename(
                        &ctx,
                        &FileName(format!("seg-{STREAM}-{from}")),
                        &FileName(format!("seg-{STREAM}-{to}")),
                    )
                    .await
                {
                    Ok(()) => Roll::Reuse { from, to },
                    Err(e) if e.0.kind() == std::io::ErrorKind::NotFound => Roll::Fresh,
                    Err(e) => return self.fail_frame(frame_scope_ids.clone(), e).await,
                }
            }
            other => other,
        };

        // 2c. Compose the frame — the header names the segment the frame
        // will actually land in (the decision above), never the snapshot.
        let header = FrameHeader {
            stream: STREAM,
            segment_seq: seg_seq,
            frame_seq,
            incarnation: st_incarnation,
            payload_len: 0, // encoder computes
            extent_count: extents.len() as u32,
        };
        let frame_bytes = frame::encode_frame(&header, &extents);

        // 3. Write + sync — no lock held.
        let local = self.dev.local();
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(cascade_storage_api::TenantContext::for_database(cascade_types::DatabaseId(0)), &span);
        let fname = FileName(format!("seg-{STREAM}-{seg_seq}"));
        let f = match local.open(&ctx, &fname, true).await {
            Ok(f) => f,
            Err(e) => {
                return self.fail_frame(frame_scope_ids.clone(), e).await;
            }
        };
        // §4.8: a fresh file's (or a renamed file's new name's) fdatasync
        // does not persist its directory entry — and an acked frame whose
        // segment name vanishes on a crash is LOST DATA, the worst kind.
        // The FIRST frame in any segment (created fresh, or landed here
        // by the §5.6 reuse rename) syncs the namespace before the write,
        // so the name is durable before anything that acks into it. (The
        // `ns_synced_segment` field has tracked this since slice 3; the
        // sync itself — and the acked-frame loss it prevented on real
        // devices, which the fake's always-durable namespace could never
        // surface — lands with the reuse work that depends on it.)
        let nsync_needed = {
            let inner = self.inner.lock().expect("store lock");
            inner
                .streams
                .get(&STREAM)
                .expect("stream")
                .ns_synced_segment
                != Some(seg_seq)
        };
        if nsync_needed {
            if let Err(e) = local.sync_namespace().await {
                return self.fail_frame(frame_scope_ids.clone(), e).await;
            }
        }
        let mut frame_buf = cascade_types::AlignedBuf::zeroed(frame_bytes.len());
        frame_buf.as_mut_slice().copy_from_slice(&frame_bytes);
        if let Err(e) = local.write_at(&ctx, f, offset, frame_buf).await {
            return self.fail_frame(frame_scope_ids.clone(), e).await;
        }
        if let Err(e) = local.sync(&ctx, f).await {
            return self.fail_frame(frame_scope_ids.clone(), e).await;
        }

        // 4. Publish under the lock: durable LSNs, tail cache, index runs,
        // and the roll decision (the rename already happened outside the
        // lock; a Reuse that fell back to Fresh simply rolls fresh).
        {
            let mut inner = self.inner.lock().expect("store lock");
            let s = inner.streams.get_mut(&STREAM).expect("stream");
            match roll {
                Roll::Stay => {}
                Roll::Fresh => {
                    s.cur_segment = s.pos.next_segment_seq;
                    s.pos.next_segment_seq += 1;
                    s.write_offset = 0;
                }
                Roll::Reuse { from, to } => {
                    debug_assert_eq!(to, s.pos.next_segment_seq);
                    s.cur_segment = to;
                    s.pos.next_segment_seq = to + 1;
                    s.write_offset = 0;
                    s.retired.retain(|&r| r != from);
                }
            }
            s.next_frame_seq = frame_seq + 1;
            s.write_offset = offset + frame_bytes.len() as u64;

            if s.ns_synced_segment != Some(seg_seq) {
                s.ns_synced_segment = Some(seg_seq);
            }
            if !controls.is_empty() {
                inner.controls_published = inner.controls_published.max(controls_through);
            }
            let cap = inner.config.cache_cap;
            for (p, ext) in planned.iter().zip(extents.iter()) {
                if ext.kind != ExtentKind::Records {
                    continue;
                }
                let scope = inner.scopes.get_mut(&p.scope).expect("planned scope");
                if scope.durable < p.durable_to {
                    scope.durable = p.durable_to;
                }
                // The frame is durable: its groups are neither staged nor
                // in flight — the recent-log cache carries them now.
                scope.in_flight.clear();
                scope.cache.extend_from_slice(&ext.bytes);
                // Spans are appended once, at append time, with their
                // commit ts (§4.4) — a flush-time push would duplicate the
                // index entry with no timestamp.
                scope.runs.push(ExtentRun {
                    lsn_start: ext.start_lsn,
                    lsn_end: Lsn(ext.start_lsn.0 + ext.bytes.len() as u64),
                    stream: STREAM,
                    segment_seq: seg_seq,
                    offset,
                });
                // Keep cache_from consistent with the cache's reach.
                scope.cache_from = Lsn(scope.durable.0 - scope.cache.len() as u64);
                // §5.3: bound the cache. Oldest bytes trim first; the
                // re-send identity check (§4.3 promise 3) verifies what
                // was trimmed against the device through the extent
                // index, so the cap bounds memory — never the law.
                if scope.cache.len() > cap {
                    let excess = scope.cache.len() - cap;
                    scope.cache.drain(..excess);
                    scope.cache_from = Lsn(scope.cache_from.0 + excess as u64);
                }
            }
            for s in inner.scopes.values_mut() {
                s.waiters.wake_all();
            }
        }
        Ok(())
    }

    /// §4.3 promise 7 + S19: a failed write/sync fails the epoch for every
    /// scope in the frame (a frame holds extents of many scopes), refuses
    /// appends until reopen, discards the frame's never-acknowledged
    /// bytes (§8.1: fence first, then discard), and rolls the stream to a
    /// fresh segment — a poisoned file never sees another write (§5.7).
    async fn fail_frame(&self, scope_ids: Vec<ScopeId>, e: IoError) -> Result<(), StoreError> {
        let _ = &scope_ids;
        let waiters: Vec<Waker> = {
            let mut inner = self.inner.lock().expect("store lock");
            // §4.3 promise 7 / S19: the failure is for EVERY scope on the
            // stream, not only the frame's — the stream's next frame would
            // land past a frame whose fate is unknown. Nothing is written
            // again until `recover_stream` has moved the durable restart
            // point past it.
            inner.stream_failed = true;
            inner.staged_controls.clear();
            for s in inner.scopes.values_mut() {
                s.failed = true;
                s.staged.clear();
                s.in_flight.clear();
                s.deficit = 0;
                s.appended = s.durable;
            }
            let st = inner.streams.get_mut(&STREAM).expect("stream");
            st.cur_segment = st.pos.next_segment_seq;
            st.pos.next_segment_seq += 1;
            st.write_offset = 0;
            inner
                .scopes
                .values_mut()
                .flat_map(|s| s.waiters.take_all().into_iter().map(|(_, w)| w))
                .collect()
        };
        for w in waiters {
            w.wake();
        }
        let _ = e;
        Err(StoreError::Failed {
            scope: scope_ids.first().copied().unwrap_or(ScopeId(0)),
        })
    }

    /// Makes a failed stream writable again (S19, §5.7) without a restart.
    /// `fail_frame` already rolled the stream to a fresh segment; this
    /// writes a manifest whose scan position is that segment, so recovery
    /// never reads the failed frame — whatever reached the old segment was
    /// never acknowledged, and a reopened writer rewrites those LSNs under
    /// its new epoch. Only once that manifest is durable is the stream
    /// writable. Called by `open_writer`; a failure leaves it failed.
    async fn recover_stream(&self) -> Result<(), StoreError> {
        let failed = self.inner.lock().expect("store lock").stream_failed;
        if !failed {
            return Ok(());
        }
        self.write_manifest().await?;
        self.inner.lock().expect("store lock").stream_failed = false;
        Ok(())
    }

    /// Parks until flush leadership has been released since `seen` (the
    /// `flush_gen` the caller read before trying to lead).
    async fn wait_flush_gen(&self, seen: u64) {
        futures_lite::future::poll_fn(|cx| {
            let mut inner = self.inner.lock().expect("store lock");
            if inner.flush_gen != seen {
                return Poll::Ready(());
            }
            inner.gen_waiters.register(seen, cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Flushes until the control op numbered `seq` is in a published
    /// frame. A frame already in flight completes first (flushes are
    /// serial), so state read after this reflects it (§4.3 promise 1).
    async fn flush_control(&self, scope: ScopeId, seq: u64) -> Result<(), StoreError> {
        loop {
            let seen = {
                let inner = self.inner.lock().expect("store lock");
                if inner.controls_published >= seq {
                    return Ok(());
                }
                if inner.stream_failed {
                    return Err(StoreError::Failed { scope });
                }
                inner.flush_gen
            };
            self.flush_some().await?;
            let done = {
                let inner = self.inner.lock().expect("store lock");
                inner.controls_published >= seq
            };
            if done {
                return Ok(());
            }
            self.wait_flush_gen(seen).await;
        }
    }

    /// Stages a control op and returns its sequence number.
    fn stage_control(inner: &mut Inner, op: ControlOp) -> u64 {
        inner.controls_staged += 1;
        inner.staged_controls.push(op);
        inner.controls_staged
    }
}


/// Reads a whole file from the flat namespace. `Ok(None)` only when the
/// file is genuinely absent (fresh store); any other error is a real I/O
/// failure and propagates — booting "fresh" over an unreadable manifest
/// would destroy the store on the next flush (S19 posture).
async fn read_file<H: BlockHandle + ?Sized>(
    h: &H,
    ctx: &OpCtx<'_>,
    name: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    let fname = FileName(name.into());
    let f = match h.open(ctx, &fname, false).await {
        Ok(f) => f,
        Err(e) if e.0.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StoreError::Io(e.0)),
    };
    let len = h.len(f).await.map_err(|e| StoreError::Io(e.0))?;
    let padded = (len as usize).div_ceil(PAD) * PAD;
    let buf = cascade_types::AlignedBuf::zeroed(padded.max(PAD));
    let back = h
        .read_at(ctx, f, 0, buf)
        .await
        .map_err(|e| StoreError::Io(e.0))?;
    Ok(Some(back.as_slice()[..len as usize].to_vec()))
}

/// Writes a whole file (create/truncate), padded to 4 KiB.
async fn write_file<H: BlockHandle + ?Sized>(
    h: &H,
    ctx: &OpCtx<'_>,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let fname = FileName(name.into());
    let f = h.open(ctx, &fname, true).await.map_err(ioe)?;
    let padded = bytes.len().div_ceil(PAD) * PAD;
    let mut buf = cascade_types::AlignedBuf::zeroed(padded.max(PAD));
    buf.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
    h.write_at(ctx, f, 0, buf).await.map_err(ioe)?;
    h.sync(ctx, f).await.map_err(ioe)?;
    Ok(())
}

/// §5.7: scan a stream from its recorded position. A frame is accepted
/// only if its CRCs hold, its segment_seq matches, and its frame_seq is
/// exactly one more than the previous frame's. The scan stops at the
/// first failure — torn (nothing valid after) unless a valid successor
/// appears at a 4 KiB boundary, which is corruption: synced-then-damaged.
#[allow(clippy::type_complexity)]
/// §5.6 detection: segments strictly below the write head that carry no
/// live extent in any scope's index, and are not already retired. The
/// caller decides durability (a manifest write) and reader counts.
fn detect_retired(inner: &Inner) -> Vec<u64> {
    let Some(s) = inner.streams.get(&STREAM) else {
        return Vec::new();
    };
    let mut live: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for scope in inner.scopes.values() {
        for r in &scope.runs {
            if r.segment_seq < s.cur_segment {
                live.insert(r.segment_seq);
            }
        }
    }
    let mut out = Vec::new();
    for seq in 0..s.cur_segment {
        if !live.contains(&seq) && !s.retired.contains(&seq) {
            out.push(seq);
        }
    }
    out
}

async fn scan_stream<H: BlockHandle + ?Sized>(
    h: &H,
    ctx: &OpCtx<'_>,
    inner: &mut Inner,
    from: &StreamPosition,
    clean_end: Option<(u64, u64)>,
    segment_size: u64,
) -> Result<(), StoreError> {
    // A failure at a position the clean-shutdown record vouches for is
    // damaged-after-clean: corruption, never a truncatable torn flush.
    let before_clean_end = |seq: u64, offset: u64| -> bool {
        match clean_end {
            Some((cseq, coff)) => seq < cseq || (seq == cseq && offset < coff),
            None => false,
        }
    };
    fn refuse(e: IoError) -> StoreError {
        StoreError::Io(e.0)
    }
    let mut seq = from.scan_segment_seq;
    let mut offset = from.scan_offset;
    let mut expected_seq = from.scan_frame_seq;
    loop {
        let mut rolled = false;
        let fname = FileName(format!("seg-{STREAM}-{seq}"));
        let f = match h.open(ctx, &fname, false).await {
            Ok(f) => f,
            Err(e) if e.0.kind() == std::io::ErrorKind::NotFound => {
                break // never written / recycled away: end of stream
            }
            Err(e) => return Err(refuse(e)), // transient I/O: trust nothing
        };
        let file_len = h.len(f).await.map_err(refuse)?;
        loop {
            if offset + PAD as u64 > file_len {
                break; // end of segment
            }
            let head = match h
                .read_at(ctx, f, offset, cascade_types::AlignedBuf::zeroed(PAD))
                .await
            {
                Ok(b) => b,
                Err(e) => return Err(refuse(e)), // I/O mid-scan: refuse, never truncate
            };
            let header = match frame::decode_header_only(&head.as_slice()[..FRAME_HEADER_LEN]) {
                Ok(hd) => hd,
                Err(_) => {
                    // Torn or damaged: is a valid successor at a 4 KiB
                    // boundary? A bounded probe (§5.7's window; slice 3
                    // bounds to 8 MiB).
                    let mut probe = offset + PAD as u64;
                    let limit = file_len.min(offset + 8 * 1024 * 1024);
                    let mut corruption = false;
                    while probe + PAD as u64 <= limit {
                        if let Ok(block) = h
                            .read_at(ctx, f, probe, cascade_types::AlignedBuf::zeroed(PAD))
                            .await
                        {
                            if let Ok(succ) =
                                frame::decode_header_only(&block.as_slice()[..FRAME_HEADER_LEN])
                            {
                                if succ.frame_seq == expected_seq && succ.segment_seq == seq {
                                    corruption = true;
                                    break;
                                }
                            }
                        }
                        probe += PAD as u64;
                    }
                    if corruption || before_clean_end(seq, offset) {
                        for s in inner.scopes.values_mut() {
                            s.failed = true;
                        }
                        return Err(StoreError::Corruption {
                            what: CorruptionSite::LogFrame {
                                scope: ScopeId(0),
                                at: Lsn(offset),
                            },
                        });
                    }
                    break; // torn tail: the stream resumes here
                }
            };
            if header.segment_seq != seq || header.frame_seq != expected_seq {
                if before_clean_end(seq, offset) {
                    for s in inner.scopes.values_mut() {
                        s.failed = true;
                    }
                    return Err(StoreError::Corruption {
                        what: CorruptionSite::LogFrame {
                            scope: ScopeId(0),
                            at: Lsn(offset),
                        },
                    });
                }
                break; // stale frame from an earlier incarnation of the segment
            }
            let total = FRAME_HEADER_LEN + header.payload_len as usize + 4;
            let padded_total = total + (PAD - total % PAD) % PAD;
            if offset + padded_total as u64 > file_len {
                break; // declared length runs past EOF: torn
            }
            let mut whole = cascade_types::AlignedBuf::zeroed(padded_total);
            whole.as_mut_slice()[..PAD].copy_from_slice(&head.as_slice()[..PAD]);
            if padded_total > PAD {
                let rest = h
                    .read_at(
                        ctx,
                        f,
                        offset + PAD as u64,
                        cascade_types::AlignedBuf::zeroed(padded_total - PAD),
                    )
                    .await;
                let rest = match rest {
                    Ok(b) => b,
                    Err(e) => return Err(refuse(e)), // I/O mid-scan: refuse
                };
                whole.as_mut_slice()[PAD..].copy_from_slice(rest.as_slice());
            }
            let decoded = match frame::decode_frame(whole.as_slice()) {
                Ok(d) => d,
                Err(_) => break, // trailer mismatch: treat as torn
            };
            // Apply the extents (rebuilds state; §5.7).
            for ext in &decoded.extents {
                let end = Lsn(ext.start_lsn.0 + ext.bytes.len() as u64);
                match ext.kind {
                    ExtentKind::Records => {
                        let s = inner.scopes.entry(ext.scope).or_default();
                        if s.durable < end {
                            s.durable = end;
                        }
                        if s.appended < end {
                            s.appended = end;
                        }
                        s.runs.push(ExtentRun {
                            lsn_start: ext.start_lsn,
                            lsn_end: end,
                            stream: STREAM,
                            segment_seq: seq,
                            offset,
                        });
                    }
                    ExtentKind::Control => {
                        let op = ControlOp::decode(&ext.bytes)?;
                        let s = inner.scopes.entry(op.scope).or_default();
                        match op.kind {
                            CTRL_CREATE | CTRL_EPOCH => {
                                s.epoch = op.epoch;
                                s.key_id = op.key_id;
                                s.dropped = false;
                                if inner.next_scope_id < op.scope.0 + 1 {
                                    inner.next_scope_id = op.scope.0 + 1;
                                }
                            }
                            CTRL_DROP => {
                                s.dropped = true;
                                s.epoch = Epoch(u64::MAX);
                            }
                            _ => {}
                        }
                    }
                }
            }
            expected_seq += 1;
            offset += padded_total as u64;
            if offset + PAD as u64 > segment_size {
                // A full segment: roll; frame_seq continues.
                seq += 1;
                offset = 0;
                rolled = true;
                break;
            }
        }
        if rolled {
            // Rolled at a full segment: the next one continues the stream.
            continue;
        }
        if offset == 0 {
            // A segment whose first position holds no acceptable frame is
            // the end of the stream (the first write into it tore).
            break;
        }
        // The segment ended (end of file, never-written space, a torn or
        // stale frame) at a nonzero offset. The flusher rolls whenever the
        // next frame does not fit, so a segment usually ends with unused
        // space and the stream continues at offset 0 of the next segment.
        // At most one frame is ever written but not synced (§5.4 item 4),
        // so a valid successor there was written only after everything
        // accepted so far was synced: it continues the stream. A reused
        // segment's stale frames fail the segment_seq check.
        if next_segment_continues(h, ctx, seq + 1, expected_seq).await? {
            seq += 1;
            offset = 0;
            continue;
        }
        break; // the tail is torn: the stream resumes here
    }
    // The scan is authoritative: rebuild the write head.
    if let Some(st) = inner.streams.get_mut(&STREAM) {
        st.pos.scan_segment_seq = seq;
        st.pos.scan_frame_seq = expected_seq;
        st.pos.scan_offset = offset;
        st.cur_segment = seq;
        st.write_offset = offset;
        st.next_frame_seq = expected_seq;
        if st.pos.next_segment_seq < seq + 1 {
            st.pos.next_segment_seq = seq + 1;
        }
    }
    // The scan is authoritative for anything it replayed; manifest state
    // stands for everything else (a manifest whose scan position is at
    // the end has nothing to replay — its durable LSN is the truth).
    for s in inner.scopes.values_mut() {
        s.appended = s.appended.max(s.durable);
        s.cache.clear();
        s.cache_from = s.durable;
    }
    Ok(())
}

/// Whether segment `seq` starts with a frame header that continues the
/// stream at `expected_seq` (§5.7: a roll leaves the previous segment's
/// tail unused). Only the header is checked here; the scan validates the
/// whole frame and stops at offset 0 if its trailer fails.
async fn next_segment_continues<H: BlockHandle + ?Sized>(
    h: &H,
    ctx: &OpCtx<'_>,
    seq: u64,
    expected_seq: u64,
) -> Result<bool, StoreError> {
    let fname = FileName(format!("seg-{STREAM}-{seq}"));
    let f = match h.open(ctx, &fname, false).await {
        Ok(f) => f,
        Err(e) if e.0.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(StoreError::Io(e.0)),
    };
    if h.len(f).await.map_err(ioe)? < PAD as u64 {
        return Ok(false);
    }
    let head = h
        .read_at(ctx, f, 0, cascade_types::AlignedBuf::zeroed(PAD))
        .await
        .map_err(ioe)?;
    Ok(matches!(
        frame::decode_header_only(&head.as_slice()[..FRAME_HEADER_LEN]),
        Ok(hd) if hd.segment_seq == seq && hd.frame_seq == expected_seq
    ))
}

fn ioe(e: IoError) -> StoreError {
    StoreError::Io(e.0)
}

/// The overlap path's tail, run under the lock after the cached-durable
/// region matched (or never existed): compare the staged region, then
/// finish — pure re-send, or stage the identical suffix.
fn staged_and_finish(
    s: &mut ScopeState,
    start: Lsn,
    bytes: &[u8],
    meta: cascade_storage_api::AppendMeta,
    overlap_end: usize,
) -> Result<(), StoreError> {
    // Staged region: [max(start, durable), overlap_end). Each group's
    // position comes from the group itself: a flush in flight has already
    // taken the earliest staged groups out of the queue without having
    // advanced the durable LSN, so the remaining ones do not start at
    // `durable`, and counting from there would compare a re-send against
    // the wrong bytes — refusing an identical one, or passing a differing
    // one.
    let staged_lo = (start.0.max(s.durable.0)) as usize;
    if staged_lo < overlap_end {
        // The accepted-but-unflushed bytes: a flush in flight has moved
        // its groups out of `staged` without advancing `durable`, so the
        // comparison reads BOTH queues — in-flight (earlier, at
        // [durable, flush_end)) and staged (later) — each group's own
        // position from the group itself, never counted from `durable`.
        let mut staged_bytes = Vec::with_capacity(overlap_end - staged_lo);
        for g in s.in_flight.iter().chain(s.staged.iter()) {
            let g_end = g.end_lsn.0;
            let g_start = g_end - g.bytes.len() as u64;
            if (staged_lo as u64) < g_end && g_start < (overlap_end as u64) {
                let lo = (staged_lo as u64).max(g_start);
                let hi = (overlap_end as u64).min(g_end);
                let off = (lo - g_start) as usize;
                let take = (hi - lo) as usize;
                staged_bytes.extend_from_slice(&g.bytes[off..off + take]);
            }
        }
        let given = &bytes[..overlap_end - start.0 as usize];
        if staged_bytes.as_slice() != &given[staged_lo - start.0 as usize..] {
            return Err(StoreError::Conflict { at: start });
        }
    }
    if start.0 as usize + bytes.len() <= s.appended.0 as usize {
        return Ok(()); // pure re-send: no further effect
    }
    // Identical overlap with an extension: stage the suffix, one group
    // per mini-transaction (the suffix starts at `appended`, a group end).
    let suffix_at = s.appended.0 as usize - start.0 as usize;
    let suffix = &bytes[suffix_at..];
    let groups = split_groups(suffix, Lsn(start.0 + suffix_at as u64));
    check_group_sizes(&groups, start)?;
    s.staged.extend(groups);
    s.appended = Lsn(start.0 + bytes.len() as u64);
    s.spans.push(AppendSpan {
        start: Lsn(start.0 + suffix_at as u64),
        len: suffix.len(),
        max_commit_ts: meta.max_commit_ts,
    });
    Ok(())
}

fn floor_of(s: &ScopeState) -> Lsn {
    s.holders.values().copied().min().unwrap_or(Lsn(0))
}

/// Framing law for one staged group (§4.3 promise 4) — the same check the
/// fake runs, against the same walker.
fn check_framing(bytes: &[u8], start: Lsn, epoch: Epoch) -> Result<(), StoreError> {
    use cascade_storage_api::FrameError;
    if bytes.is_empty() {
        return Err(StoreError::BadFrame { at: start, reason: FrameError::BadLength });
    }
    let mut at = 0usize;
    let mut last = None;
    while at < bytes.len() {
        let f = walk(&bytes[at..]).map_err(|e| StoreError::BadFrame {
            at: Lsn(start.0 + at as u64),
            reason: match e {
                cascade_wal_format::WalkError::BadCrc => FrameError::BadCrc,
                cascade_wal_format::WalkError::Truncated
                | cascade_wal_format::WalkError::UnknownVersion(_) => FrameError::BadLength,
                cascade_wal_format::WalkError::UnknownFlags(_) => FrameError::UnknownFrame,
            },
        })?;
        if f.lsn != start.0 + at as u64 {
            return Err(StoreError::BadFrame {
                at: Lsn(start.0 + at as u64),
                reason: FrameError::BadLsn,
            });
        }
        if f.epoch != epoch.0 {
            return Err(StoreError::BadFrame {
                at: Lsn(start.0 + at as u64),
                reason: FrameError::BadEpoch,
            });
        }
        at += f.total;
        last = Some(f);
    }
    if at != bytes.len() {
        return Err(StoreError::BadFrame {
            at: Lsn(start.0 + at as u64),
            reason: FrameError::BadLength,
        });
    }
    let last = last.expect("non-empty checked");
    let ends_group = (last.format_version == 3 && last.group_end) || last.format_version == 2;
    if !ends_group {
        return Err(StoreError::BadFrame {
            at: Lsn(start.0 + at as u64),
            reason: FrameError::NotGroupEnd,
        });
    }
    Ok(())
}

/// Splits framed bytes (already checked by `check_framing`) into one
/// pending group per mini-transaction (§5.4 item 3: the flusher cuts a
/// scope's queue only at group ends). A writer sends a whole group-commit
/// batch as one append; staging it as one group would make the batch, not
/// the mini-transaction, the unit the DRR planner and the frame cap see.
fn split_groups(bytes: &[u8], start: Lsn) -> Vec<PendingGroup> {
    let mut out = Vec::new();
    let mut group_start = 0usize;
    let mut at = 0usize;
    while at < bytes.len() {
        // The bytes passed `check_framing`; a walk that fails anyway keeps
        // the rest as one group rather than guess at boundaries.
        let Ok(f) = walk(&bytes[at..]) else {
            out.push(PendingGroup {
                bytes: bytes[group_start..].to_vec(),
                end_lsn: Lsn(start.0 + bytes.len() as u64),
            });
            return out;
        };
        at += f.total;
        let ends_group = (f.format_version == 3 && f.group_end) || f.format_version == 2;
        if ends_group || at == bytes.len() {
            out.push(PendingGroup {
                bytes: bytes[group_start..at].to_vec(),
                end_lsn: Lsn(start.0 + at as u64),
            });
            group_start = at;
        }
    }
    out
}

/// §5.4 item 6: a mini-transaction is at most the frame cap. A larger one
/// could never be planned into any frame, so it is refused at the
/// boundary instead of failing every later flush.
fn check_group_sizes(groups: &[PendingGroup], start: Lsn) -> Result<(), StoreError> {
    if groups.iter().any(|g| g.bytes.len() > FRAME_CAP) {
        let _ = start;
        return Err(StoreError::Unsupported(
            "a mini-transaction exceeds the log store's 1 MiB frame cap",
        ));
    }
    Ok(())
}

impl<D: BlockDevice + 'static> LogStore<D> {

    /// Serves whole records from one scope's located runs (the shared read
    /// path of `read_log` and subscriptions). `from` must be a record
    /// boundary the reader learned from the log (§4.4 promise 3).
    async fn serve(
        &self,
        scope: ScopeId,
        st: &ReadView,
        from: Lsn,
        max_bytes: usize,
        ctx: &OpCtx<'_>,
    ) -> Result<LogChunk, StoreError> {
        let floor = st.floor;
        if from < floor {
            return Err(StoreError::Truncated { floor });
        }
        if from >= st.durable {
            return Ok(LogChunk {
                start: from,
                bytes: Vec::new(),
                end: from,
                durable: st.durable,
            });
        }
        // Reads continue across runs until about `max_bytes` or the
        // durable LSN — an extent boundary is only an internal cut (it is
        // a group end, §5.4), never a chunk boundary the caller chases.
        let serve_until = st.durable.0.min(from.0 + max_bytes.max(1) as u64);
        let local = self.dev.local();
        let mut out: Vec<u8> = Vec::new();
        let mut pos = from;
        while (pos.0 as usize) < serve_until as usize {
            let run = st
                .runs
                .iter()
                .find(|r| r.lsn_start <= pos && pos < r.lsn_end)
                .ok_or(StoreError::NotRecordBoundary { at: pos })?
                .clone();
            // §5.6: the read holds a per-segment reader count — a reuse
            // (rename) never touches a segment a reader is inside.
            {
                let mut inner = self.inner.lock().expect("store lock");
                *inner.readers.entry(run.segment_seq).or_insert(0) += 1;
            }
            let read = async {
                let fname = FileName(format!("seg-{STREAM}-{}", run.segment_seq));
                let f = local.open(ctx, &fname, false).await.map_err(ioe)?;
                let head = local
                    .read_at(ctx, f, run.offset, cascade_types::AlignedBuf::zeroed(PAD))
                    .await
                    .map_err(ioe)?;
                let header = frame::decode_header_only(&head.as_slice()[..FRAME_HEADER_LEN])
                    .map_err(|_| StoreError::Corruption {
                        what: CorruptionSite::LogFrame { scope, at: Lsn(run.offset) },
                    })?;
                let total = FRAME_HEADER_LEN + header.payload_len as usize + 4;
                let padded_total = total + (PAD - total % PAD) % PAD;
                let mut whole = cascade_types::AlignedBuf::zeroed(padded_total);
                whole.as_mut_slice()[..PAD].copy_from_slice(&head.as_slice()[..PAD]);
                if padded_total > PAD {
                    let rest = local
                        .read_at(
                            ctx,
                            f,
                            run.offset + PAD as u64,
                            cascade_types::AlignedBuf::zeroed(padded_total - PAD),
                        )
                        .await
                        .map_err(ioe)?;
                    whole.as_mut_slice()[PAD..].copy_from_slice(rest.as_slice());
                }
                let decoded = frame::decode_frame(whole.as_slice())
                    .map_err(|_| StoreError::Corruption {
                        what: CorruptionSite::LogFrame { scope, at: Lsn(run.offset) },
                    })?;
                // The extent carrying `pos`.
                let mut found: Option<(usize, Vec<u8>, Lsn)> = None; // payload offset, bytes, start lsn
                let mut at = FRAME_HEADER_LEN as u64;
                for ext in &decoded.extents {
                    let elen = ext.bytes.len() as u64;
                    if ext.kind == ExtentKind::Records
                        && ext.scope == scope
                        && ext.start_lsn <= pos
                        && pos < Lsn(ext.start_lsn.0 + elen)
                    {
                        found = Some((at as usize, ext.bytes.clone(), ext.start_lsn));
                        break;
                    }
                    at += frame::EXTENT_HEAD_LEN as u64 + elen;
                }
                // §5.6's read law: the extent header must match what the
                // extent index promised (segment, extent start) — a read
                // that races a reuse, or any index/disk divergence, fails
                // `Truncated` instead of serving another scope's log.
                match found {
                    Some((off, bytes, ext_start))
                        if header.segment_seq == run.segment_seq
                            && ext_start == run.lsn_start =>
                    {
                        Ok((off, bytes, ext_start))
                    }
                    Some(_) | None => Err(StoreError::Truncated { floor: st.floor }),
                }
            }
            .await;
            {
                let mut inner = self.inner.lock().expect("store lock");
                if let Some(c) = inner.readers.get_mut(&run.segment_seq) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        inner.readers.remove(&run.segment_seq);
                    }
                }
            }
            let (_, bytes, ext_start) = read?;
            let in_extent = (pos.0 - ext_start.0) as usize;
            // Every position must be a record boundary (§4.4 P3); later
            // extents start at group ends, so their walk is trivial.
            let mut rec_at = 0usize;
            let mut boundary = false;
            while rec_at <= in_extent && rec_at < bytes.len() {
                if rec_at == in_extent {
                    boundary = true;
                    break;
                }
                let f = walk(&bytes[rec_at..]).map_err(|_| StoreError::Corruption {
                    what: CorruptionSite::LogFrame { scope, at: pos },
                })?;
                rec_at += f.total;
            }
            if !boundary {
                return Err(StoreError::NotRecordBoundary { at: pos });
            }
            // Whole records, at least one, bounded by the extent end (a
            // group end, §5.4) and the durable LSN (§4.4 P1).
            let mut end = in_extent;
            while (ext_start.0 + end as u64) < serve_until && end < bytes.len() {
                let f = walk(&bytes[end..]).map_err(|_| StoreError::Corruption {
                    what: CorruptionSite::LogFrame { scope, at: pos },
                })?;
                end += f.total;
            }
            out.extend_from_slice(&bytes[in_extent..end]);
            pos = Lsn(ext_start.0 + end as u64);
        }
        Ok(LogChunk {
            start: from,
            bytes: out,
            end: pos,
            durable: st.durable,
        })
    }

    async fn flush_until(&self, scope: ScopeId, lsn: Lsn) -> Result<(), StoreError> {
        // §5.4's production shape: a running background flusher owns the
        // flushing — waiters park and are woken by the publish; the park
        // latency is the window (the group-commit delay). The flag never
        // clears (a flusher dies only with the store itself).
        let background = self.flusher_running.load(Ordering::Acquire);
        loop {
            {
                let inner = self.inner.lock().expect("store lock");
                let s = inner.scopes.get(&scope).ok_or(StoreError::UnknownScope(scope))?;
                if s.failed {
                    return Err(StoreError::Failed { scope });
                }
                if s.dropped {
                    return Err(StoreError::UnknownScope(scope));
                }
                if s.durable >= lsn {
                    return Ok(());
                }
            }
            let (before, seen_gen) = {
                let inner = self.inner.lock().expect("store lock");
                (
                    inner.scopes.get(&scope).map(|s| s.durable).unwrap_or(Lsn(0)),
                    inner.flush_gen,
                )
            };
            if !background {
                // Waiting is what triggers a flush (§4.3). With a
                // background flusher this would race it for nothing —
                // the flusher's window IS the latency bound.
                self.flush_some().await?;
            }
            let (after, appended) = {
                let inner = self.inner.lock().expect("store lock");
                (
                    inner.scopes.get(&scope).map(|s| s.durable).unwrap_or(Lsn(0)),
                    inner.scopes.get(&scope).map(|s| s.appended).unwrap_or(Lsn(0)),
                )
            };
            if after >= lsn {
                return Ok(());
            }
            if after == before {
                if appended < lsn {
                    // The wait reaches past everything ever appended: no
                    // flush can ever cover it — refuse with the frontier
                    // the caller must append up to (§4.3 promise 2's
                    // frontier, surfaced to the waiter).
                    return Err(StoreError::Gap { expected: appended });
                }
                // No progress and no failure: the request reaches past
                // everything staged — park until a flush publishes (a
                // background flusher's, or another task's inline one).
                futures_lite::future::poll_fn(|cx| {
                    let mut inner = self.inner.lock().expect("store lock");
                    // A leader that was busy when this task tried has
                    // finished since: go round and try to lead again.
                    let gen_moved = inner.flush_gen != seen_gen;
                    let leader_busy = self.flush_leader.load(Ordering::Acquire);
                    if gen_moved {
                        return Poll::Ready(());
                    }
                    if let Some(s) = inner.scopes.get_mut(&scope) {
                        // Dropped or failed: wake the loop head, which
                        // reports it. Re-queueing would park forever.
                        if s.dropped || s.failed {
                            return Poll::Ready(());
                        }
                        if s.durable >= lsn {
                            return Poll::Ready(());
                        }
                        // This waiter's own bytes are still staged —
                        // without a background flusher it must flush
                        // again rather than sleep: the flush it lost the
                        // leadership race for may have snapshotted before
                        // its append, and every other flusher on this
                        // scope may be on its way out. Sleeping here is
                        // how a writer parks forever once the other
                        // writers stop. WITH a background flusher the
                        // staged bytes are covered within the window —
                        // the publish wakes us — so sleeping is correct.
                        // ...but only when no flush is in flight: while one
                        // is, retrying immediately returns at once and spins
                        // (on one reactor, forever — the leader's I/O never
                        // gets polled). Its release moves `flush_gen` and
                        // wakes this registration.
                        if !background && !s.staged.is_empty() && !leader_busy {
                            return Poll::Ready(());
                        }
                        s.waiters.register(lsn, cx.waker().clone());
                    } else {
                        return Poll::Ready(());
                    }
                    Poll::Pending
                })
                .await;
            }
        }
    }
}


impl<D: BlockDevice + 'static> LogStore<D> {
    fn self_arc(&self) -> Result<Arc<Self>, StoreError> {
        self.me
            .get()
            .and_then(|w| w.upgrade())
            .ok_or(StoreError::Unavailable)
    }
}

impl<D: BlockDevice + 'static> LogSink for LogStore<D> {
    fn open_writer<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        epoch: Epoch,
    ) -> cascade_types::LocalBoxFuture<'a, Result<Lsn, StoreError>> {
        Box::pin(async move {
            // A failed stream is made writable again first (S19): nothing
            // of this open is staged on a stream that cannot flush.
            let recover = {
                let inner = self.inner.lock().expect("store lock");
                let s = inner.scopes.get(&scope).ok_or(StoreError::UnknownScope(scope))?;
                !s.dropped && epoch > s.epoch && inner.stream_failed
            };
            if recover {
                self.recover_stream().await?;
            }
            let seq = {
                let mut inner = self.inner.lock().expect("store lock");
                if inner.stream_failed {
                    return Err(StoreError::Failed { scope });
                }
                let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
                if s.dropped {
                    return Err(StoreError::Fenced { current: s.epoch });
                }
                if epoch == s.epoch {
                    // A retried open returns the durable LSN unchanged
                    // (§4.3 promise 1).
                    return Ok(s.durable);
                }
                if epoch < s.epoch {
                    return Err(StoreError::Fenced { current: s.epoch });
                }
                // A new epoch discards accepted-but-unflushed bytes from
                // older epochs — they were never acknowledged (§4.3
                // promise 1) — so the contiguity frontier falls back to
                // the durable LSN, and their spans die with them. Clears
                // a failed epoch too (§8.1 step 4).
                s.staged.clear();
                s.deficit = 0;
                s.appended = s.durable;
                s.spans.retain(|sp| sp.start < s.durable);
                s.failed = false;
                // The epoch applies in memory NOW — the control extent
                // (staged below) is what makes it durable.
                s.epoch = epoch;
                let key_id = s.key_id;
                Self::stage_control(
                    &mut inner,
                    ControlOp {
                        kind: CTRL_EPOCH,
                        scope,
                        epoch,
                        key_id,
                    },
                )
            };
            // §4.3 promise 1: the fence is durable, and any frame that was
            // already in flight has completed, before the durable LSN is
            // read — an old-epoch frame publishing after this point would
            // otherwise hand the new writer LSNs that are already taken.
            self.flush_control(scope, seq).await?;
            self.write_manifest().await?;
            let mut inner = self.inner.lock().expect("store lock");
            let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
            // An in-flight old-epoch frame may have published while this
            // open waited: the contiguity frontier starts at its end.
            s.appended = s.appended.max(s.durable);
            Ok(s.durable)
        })
    }

    fn append<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        epoch: Epoch,
        start: Lsn,
        bytes: &'a [u8],
        meta: cascade_storage_api::AppendMeta,
    ) -> cascade_types::LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            enum Step {
                /// Everything decided under the lock; the value is the
                /// append's answer.
                Done(Result<(), StoreError>),
                /// A durable region the cache no longer covers: verify it
                /// against the device (the extent index locates it, §5.5),
                /// then restart the decision.
                Verify {
                    from: Lsn,
                    expected: Vec<u8>,
                    view: ReadView,
                },
            }
            // Durable ranges already verified against the device in an
            // earlier pass of this append. Durable bytes never change on
            // disk, so a verdict survives the unlock/re-lock that the
            // verification needs.
            let mut verified: Vec<(u64, u64)> = Vec::new();
            loop {
                let step = {
                    let mut inner = self.inner.lock().expect("store lock");
                    let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
                    if s.dropped {
                        Step::Done(Err(StoreError::Fenced { current: s.epoch }))
                    } else if s.failed {
                        Step::Done(Err(StoreError::Failed { scope }))
                    } else if epoch < s.epoch {
                        // The epoch check happens before anything else
                        // mutable — a re-send from a fenced epoch fails
                        // Fenced, not Conflict.
                        Step::Done(Err(StoreError::Fenced { current: s.epoch }))
                    } else if let Err(e) = check_framing(bytes, start, epoch) {
                        Step::Done(Err(e))
                    } else if start > s.appended {
                        Step::Done(Err(StoreError::Gap { expected: s.appended }))
                    } else if start < s.appended {
                        // Overlap: identical bytes only (§4.3 promise 3) —
                        // against the recent tail (§5.3) for cached durable
                        // bytes, against the DEVICE for trimmed durable
                        // bytes (the cache is a pure optimization: the cap
                        // bounds memory, never the law), and against the
                        // staged queue for accepted-but-unflushed ones.
                        let overlap_end = (start.0 as usize + bytes.len()).min(s.appended.0 as usize);
                        // The durable part of the overlap the cache no
                        // longer holds: below cache_from, minus what an
                        // earlier pass already verified.
                        let evict_hi = overlap_end
                            .min(s.durable.0 as usize)
                            .min(s.cache_from.0 as usize);
                        let mut evict: Vec<(u64, u64)> = Vec::new();
                        let mut lo = start.0;
                        while (lo as usize) < evict_hi {
                            if let Some((_, vhi)) =
                                verified.iter().find(|(vlo, vhi)| *vlo <= lo && lo < *vhi)
                            {
                                lo = *vhi;
                                continue;
                            }
                            let next_verified = verified
                                .iter()
                                .filter(|(vlo, _)| *vlo > lo)
                                .map(|(vlo, _)| *vlo)
                                .min()
                                .unwrap_or(evict_hi as u64);
                            let hi = next_verified.min(evict_hi as u64);
                            evict.push((lo, hi));
                            lo = hi;
                        }
                        if let Some(&(elo, ehi)) = evict.first() {
                            // Verify OUTSIDE the lock (device I/O must
                            // never hold the state mutex), then restart the
                            // decision. One piece per pass; the rest
                            // re-classify on the next ones, skipping the
                            // verified prefix.
                            let view = s.view(Lsn(elo));
                            let (elo_us, ehi_us) = (elo as usize, ehi as usize);
                            Step::Verify {
                                from: Lsn(elo),
                                expected: bytes[elo_us - start.0 as usize..ehi_us - start.0 as usize]
                                    .to_vec(),
                                view,
                            }
                        } else {
                            // Cached durable region:
                            // [max(start, cache_from), min(overlap_end, durable)).
                            let durable_lo = start.0.max(s.cache_from.0) as usize;
                            let durable_hi = overlap_end.min(s.durable.0 as usize);
                            if durable_lo < durable_hi {
                                let cache_off = durable_lo - s.cache_from.0 as usize;
                                let cached =
                                    &s.cache[cache_off..cache_off + (durable_hi - durable_lo)];
                                let given = &bytes[..overlap_end - start.0 as usize];
                                let given_slice = &given
                                    [durable_lo - start.0 as usize..durable_hi - start.0 as usize];
                                if cached != given_slice {
                                    Step::Done(Err(StoreError::Conflict { at: start }))
                                } else {
                                    Step::Done(staged_and_finish(
                                        s, start, bytes, meta, overlap_end,
                                    ))
                                }
                            } else {
                                Step::Done(staged_and_finish(
                                    s, start, bytes, meta, overlap_end,
                                ))
                            }
                        }
                    } else {
                        // Fresh append: one staged group per
                        // mini-transaction (S16 — the planner never
                        // splits a group; §5.4 — it cuts only between).
                        let groups = split_groups(bytes, start);
                        if let Err(e) = check_group_sizes(&groups, start) {
                            Step::Done(Err(e))
                        } else {
                            s.staged.extend(groups);
                            s.appended = Lsn(start.0 + bytes.len() as u64);
                            s.spans.push(AppendSpan {
                                start,
                                len: bytes.len(),
                                max_commit_ts: meta.max_commit_ts,
                            });
                            Step::Done(Ok(()))
                        }
                    }
                };
                match step {
                    Step::Done(r) => return r,
                    Step::Verify { from, expected, view } => {
                        let chunk = match self.serve(scope, &view, from, expected.len(), ctx).await
                        {
                            Ok(c) => c,
                            // A re-send that does not line up with the log
                            // cannot be proven identical: conflict, not a
                            // boundary complaint — and not `Truncated`
                            // either (the runs may be pruned below the
                            // re-send's start): §4.3 promise 3 admits Ok
                            // or Conflict for a re-send, nothing else.
                            Err(StoreError::NotRecordBoundary { .. })
                            | Err(StoreError::Truncated { .. }) => {
                                return Err(StoreError::Conflict { at: start });
                            }
                            Err(e) => return Err(e),
                        };
                        // serve() ends chunks at whole-record boundaries —
                        // it may overshoot `max_bytes` (the chunk is "about"
                        // the request, §5.5), so the compared region is the
                        // requested PREFIX.
                        if chunk.start != from
                            || chunk.bytes.len() < expected.len()
                            || chunk.bytes.as_slice()[..expected.len()] != *expected.as_slice()
                        {
                            return Err(StoreError::Conflict { at: start });
                        }
                        verified.push((from.0, from.0 + expected.len() as u64));
                    }
                }
            }
        })
    }

    fn durable_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        let inner = self.inner.lock().expect("store lock");
        inner
            .scopes
            .get(&scope)
            .map(|s| s.durable)
            .ok_or(StoreError::UnknownScope(scope))
    }

    fn wait_durable<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        lsn: Lsn,
    ) -> cascade_types::LocalBoxFuture<'a, Result<Lsn, StoreError>> {
        Box::pin(async move {
            self.flush_until(scope, lsn).await?;
            let inner = self.inner.lock().expect("store lock");
            inner
                .scopes
                .get(&scope)
                .map(|s| s.durable)
                .ok_or(StoreError::UnknownScope(scope))
        })
    }
}

impl<D: BlockDevice + 'static> LogStore<D> {
    /// The appended watermark — a diagnostic the noisy-neighbor test
    /// reads (how much a scope has staged beyond its durable LSN).
    pub fn appended_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        let inner = self.inner.lock().expect("store lock");
        inner
            .scopes
            .get(&scope)
            .map(|s| s.appended)
            .ok_or(StoreError::UnknownScope(scope))
    }

    /// The recent-log cache's oldest covered byte (§5.3 diagnostic):
    /// durable bytes below this were trimmed; the re-send identity check
    /// verifies them against the device. Always ≤ the durable LSN.
    pub fn recent_cache_from(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        let inner = self.inner.lock().expect("store lock");
        inner
            .scopes
            .get(&scope)
            .map(|s| s.cache_from)
            .ok_or(StoreError::UnknownScope(scope))
    }

    /// Frames written to the shared stream so far (§5.4 diagnostic): the
    /// group-commit tests read the delta across a window.
    pub fn frames_written(&self) -> u64 {
        let inner = self.inner.lock().expect("store lock");
        inner
            .streams
            .get(&STREAM)
            .map(|s| s.next_frame_seq)
            .unwrap_or(0)
    }

    /// Segments currently retired (§5.6 diagnostic): every extent below
    /// the retained floor, a durable manifest no longer referencing
    /// them, reusable at the next roll.
    pub fn retired_segments(&self) -> Vec<u64> {
        let inner = self.inner.lock().expect("store lock");
        inner
            .streams
            .get(&STREAM)
            .map(|s| s.retired.clone())
            .unwrap_or_default()
    }
}

impl<D: BlockDevice + 'static> LogSource for LogStore<D> {
    fn read_log<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        from: Lsn,
        max_bytes: usize,
    ) -> cascade_types::LocalBoxFuture<'a, Result<LogChunk, StoreError>> {
        Box::pin(async move {
            // A view, not a clone of the state: the state holds the log.
            let view = {
                let inner = self.inner.lock().expect("store lock");
                inner
                    .scopes
                    .get(&scope)
                    .ok_or(StoreError::UnknownScope(scope))?
                    .view(from)
            };
            self.serve(scope, &view, from, max_bytes, ctx).await
        })
    }

    fn subscribe(
        &self,
        _ctx: &OpCtx<'_>,
        scope: ScopeId,
        from: Lsn,
    ) -> Box<dyn LogSubscription> {
        let store = self.self_arc().expect("subscribe on a live store");
        Box::new(StoreSubscription {
            store,
            scope,
            pos: from,
        })
    }

    fn set_retained_from<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        holder: RetentionHolder,
        lsn: Lsn,
    ) -> cascade_types::LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let pruned = {
                let mut inner = self.inner.lock().expect("store lock");
                let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
                // The floor never regresses: a holder's value only moves
                // forward, a new holder registers at or above it (§4.4 P4).
                // It also never passes the durable LSN: a holder claiming not
                // to need log it does not have yet is a lie that would make
                // every read at the durable point fail Truncated — and strand
                // a subscription parked there, since nothing new would lower
                // the floor back under it.
                let clamped = lsn.min(s.durable).max(floor_of(s));
                s.holders.insert(holder, clamped);
                // §5.6: the index prunes wholly-retired runs (reads below
                // the floor are Truncated anyway) — the pruning is what
                // makes a segment's extent count reach zero. The spans
                // (the time index) are NOT pruned: `append_before_time`
                // needs them to answer Truncated, not a silent log end.
                let new_floor = floor_of(s);
                let before = s.runs.len();
                s.runs.retain(|r| r.lsn_end > new_floor);
                before != s.runs.len()
            };
            if !pruned {
                return Ok(());
            }
            // Newly-retired segments need the durability precondition
            // before reuse may touch them (§5.6): a durable manifest that
            // no longer references them. The manifest written here also
            // dir-syncs (§4.8), which is what makes any earlier segment
            // creations durable.
            let newly = {
                let mut inner = self.inner.lock().expect("store lock");
                let newly = detect_retired(&inner);
                let s = inner.streams.get_mut(&STREAM).expect("stream");
                s.retired.extend(newly.iter().copied());
                newly
            };
            if !newly.is_empty() {
                self.write_manifest().await?;
            }
            Ok(())
        })
    }

    fn release_holder<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        holder: RetentionHolder,
    ) -> cascade_types::LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut inner = self.inner.lock().expect("store lock");
            let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
            s.holders.remove(&holder);
            Ok(())
        })
    }

    fn retained_floor(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        let inner = self.inner.lock().expect("store lock");
        inner
            .scopes
            .get(&scope)
            .map(floor_of)
            .ok_or(StoreError::UnknownScope(scope))
    }

    fn retention_holders(&self, scope: ScopeId) -> Result<Vec<HolderReport>, StoreError> {
        let inner = self.inner.lock().expect("store lock");
        let s = inner
            .scopes
            .get(&scope)
            .ok_or(StoreError::UnknownScope(scope))?;
        Ok(s.holders
            .iter()
            .map(|(holder, lsn)| HolderReport {
                holder: *holder,
                lsn: *lsn,
                lag: s.durable.0.saturating_sub(lsn.0),
            })
            .collect())
    }

    fn append_before_time<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        ts: Hlc,
    ) -> cascade_types::LocalBoxFuture<'a, Result<Lsn, StoreError>> {
        Box::pin(async move {
            let inner = self.inner.lock().expect("store lock");
            let s = inner.scopes.get(&scope).ok_or(StoreError::UnknownScope(scope))?;
            if s.spans.is_empty() && s.durable > Lsn(0) {
                // The time index is lost (crash before the next manifest
                // write) — answering the log end would silently restore
                // commits the caller asked to exclude (§4.4).
                return Err(StoreError::Unsupported(
                    "append time index unavailable after recovery",
                ));
            }
            let answer = s
                .spans
                .iter()
                .find(|sp| sp.max_commit_ts.is_some_and(|t| t > ts))
                .map(|sp| sp.start)
                .unwrap_or(s.durable);
            let floor = floor_of(s);
            if answer < floor {
                return Err(StoreError::Truncated { floor });
            }
            Ok(answer)
        })
    }
}

/// A subscription cursor (§5.5): reads what is durable, triggers a flush
/// at the end, and parks until the next advance.
struct StoreSubscription<D: BlockDevice + 'static> {
    store: Arc<LogStore<D>>,
    scope: ScopeId,
    pos: Lsn,
}

impl<D: BlockDevice + 'static> LogSubscription for StoreSubscription<D> {
    fn next(&mut self) -> cascade_types::LocalBoxFuture<'_, Result<LogChunk, StoreError>> {
        Box::pin(async move {
            loop {
                let chunk = {
                    // A view, not a clone of the state: the state holds the log.
                    let (failed, dropped, view) = {
                        let inner = self.store.inner.lock().expect("store lock");
                        let s = inner
                            .scopes
                            .get(&self.scope)
                            .ok_or(StoreError::UnknownScope(self.scope))?;
                        (s.failed, s.dropped, s.view(self.pos))
                    };
                    if failed {
                        return Err(StoreError::Failed { scope: self.scope });
                    }
                    if dropped {
                        // Dropped while this subscription was parked on
                        // it: end, never park again (§4.4 — a subscription
                        // ends with an error when its scope is dropped).
                        return Err(StoreError::UnknownScope(self.scope));
                    }
                    if self.pos < view.durable {
                        let span = cascade_telemetry::Span::noop();
                        let ctx = test_ctx(&span, 0);
                        Some(
                            self.store
                                .serve(self.scope, &view, self.pos, 1024 * 1024, &ctx)
                                .await?,
                        )
                    } else {
                        None
                    }
                };
                if let Some(chunk) = chunk {
                    self.pos = chunk.end;
                    return Ok(chunk);
                }
                // At the durable LSN: waiting triggers a flush (§4.3),
                // then serve; only a truly idle scope parks.
                self.store.flush_until(self.scope, self.pos).await?;
                {
                    let inner = self.store.inner.lock().expect("store lock");
                    let st = inner
                        .scopes
                        .get(&self.scope)
                        .ok_or(StoreError::UnknownScope(self.scope))?;
                    if self.pos < st.durable {
                        continue;
                    }
                }
                futures_lite::future::poll_fn(|cx| {
                    let mut inner = self.store.inner.lock().expect("store lock");
                    if let Some(s) = inner.scopes.get_mut(&self.scope) {
                        // A dropped or failed scope ends the wait — the
                        // loop head turns this into the error. Re-queueing
                        // here would swallow the wake and park forever on
                        // a scope that will never progress.
                        if s.dropped || s.failed {
                            return Poll::Ready(());
                        }
                        if self.pos < s.durable {
                            return Poll::Ready(());
                        }
                        s.waiters.register(self.pos, cx.waker().clone());
                    } else {
                        // The scope is gone: report it through the loop.
                        return Poll::Ready(());
                    }
                    Poll::Pending
                })
                .await;
            }
        })
    }
}

impl<D: BlockDevice + 'static> LogScopes for LogStore<D> {
    fn create_scope<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        initial: Epoch,
        key: KeyRef,
    ) -> cascade_types::LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let initial = Epoch::issued(initial.0);
            let seq = {
                let mut inner = self.inner.lock().expect("store lock");
                if inner.stream_failed {
                    return Err(StoreError::Failed { scope });
                }
                if inner.scopes.contains_key(&scope) {
                    return Err(StoreError::ScopeExists(scope));
                }
                if scope.0 >= inner.next_scope_id {
                    inner.next_scope_id = scope.0 + 1;
                }
                inner.scopes.insert(
                    scope,
                    ScopeState {
                        epoch: initial,
                        key_id: key.key_id,
                        ..ScopeState::default()
                    },
                );
                Self::stage_control(
                    &mut inner,
                    ControlOp {
                        kind: CTRL_CREATE,
                        scope,
                        epoch: initial,
                        key_id: key.key_id,
                    },
                )
            };
            // The creation is durable before create returns (a control
            // extent — fencing's durability rides the same law, §5.2).
            self.flush_control(scope, seq).await?;
            self.write_manifest().await?;
            Ok(())
        })
    }

    fn drop_scope<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
    ) -> cascade_types::LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let seq = {
                let mut inner = self.inner.lock().expect("store lock");
                if inner.stream_failed {
                    return Err(StoreError::Failed { scope });
                }
                let s = inner.scopes.get_mut(&scope).ok_or(StoreError::UnknownScope(scope))?;
                // Fence every epoch at once.
                s.epoch = Epoch(u64::MAX);
                s.waiters.wake_all();
                if s.holders.is_empty() {
                    inner.scopes.remove(&scope);
                } else {
                    // Freed once no holder remains (§4.6).
                    s.dropped = true;
                }
                Self::stage_control(
                    &mut inner,
                    ControlOp {
                        kind: CTRL_DROP,
                        scope,
                        epoch: Epoch(u64::MAX),
                        key_id: 0,
                    },
                )
            };
            self.flush_control(scope, seq).await?;
            self.write_manifest().await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drr::PendingGroup;

    /// The in-flight re-send law (§4.3 promise 3): a retry that lands on
    /// a region a flush has taken into I/O — groups moved out of `staged`
    /// into `in_flight`, `durable` not yet advanced — is verifiable as
    /// identical, not refused as Conflict. (The concurrency window this
    /// exercises cannot be hit from an external test: the fake device
    /// completes a flush inline.)
    #[test]
    fn a_resend_over_an_in_flight_flush_is_compared_against_it() {
        let mut s = ScopeState {
            durable: Lsn(100),
            appended: Lsn(200),
            in_flight: vec![PendingGroup {
                bytes: vec![0xAA; 100],
                end_lsn: Lsn(200),
            }],
            ..ScopeState::default()
        };

        // Identical re-send over the in-flight region: accepted.
        let ok = staged_and_finish(&mut s, Lsn(100), &[0xAA; 100], meta_none(), 100);
        assert!(ok.is_ok(), "identical re-send over in-flight: {ok:?}");
        assert_eq!(s.appended, Lsn(200), "pure re-send: nothing re-staged");

        // Differing re-send over the same region: Conflict.
        let mut forged = vec![0xAA; 50];
        forged.extend_from_slice(&[0xBB; 50]);
        assert!(matches!(
            staged_and_finish(&mut s, Lsn(100), &forged, meta_none(), 200),
            Err(StoreError::Conflict { at: Lsn(100) })
        ));

        // In-flight + staged, split across the two queues: the comparison
        // reads both. [100, 250) with in-flight [100, 200) and staged
        // [200, 250): identical is accepted, a forged staged byte is not.
        s.in_flight = vec![PendingGroup {
            bytes: vec![0xAA; 100],
            end_lsn: Lsn(200),
        }];
        s.staged = std::collections::VecDeque::from([PendingGroup {
            bytes: vec![0xCC; 50],
            end_lsn: Lsn(250),
        }]);
        let _ = &s;
        let mut whole = vec![0xAA; 100];
        whole.extend_from_slice(&[0xCC; 50]);
        assert!(staged_and_finish(&mut s, Lsn(100), &whole, meta_none(), 250).is_ok());
        whole[120] ^= 0xFF;
        assert!(matches!(
            staged_and_finish(&mut s, Lsn(100), &whole, meta_none(), 250),
            Err(StoreError::Conflict { .. })
        ));
    }

    fn meta_none() -> cascade_storage_api::AppendMeta {
        cascade_storage_api::AppendMeta {
            max_commit_ts: None,
            writer_durable: Lsn(0),
        }
    }
}
