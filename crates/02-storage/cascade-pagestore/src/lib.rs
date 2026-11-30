//! The page store (storage-layer-design.md §6): it ingests each attached
//! scope's log, applies the records to pages through `cascade-redo`,
//! writes pages to disk in the background through a doublewrite area, and
//! serves pages exactly as of an LSN. Commits never wait for it — the page
//! store sees only a [`LogSource`], never a sink.
//!
//! # M7 slice 1: what is pull-shaped
//!
//! The log store's first slice flushed inline on the calling task and left
//! the per-stream flusher task for a later slice. This slice makes the same
//! trade, for the same reason: the contract laws are identical either way,
//! and they are what the suites pin.
//!
//! | §6 says | This slice does |
//! | :--- | :--- |
//! | a subscription per scope, driven from a shared scheduler (§6.2) | **catch-up on demand**: `get_page` pulls the log with `read_log` until it reaches `at_lsn` (§4.5 promise 3). [`catch_up`] ingests without a read. |
//! | per-page redo chains, applied at read time (§6.2, §6.4) | pages are applied eagerly and kept in a bounded per-scope cache; clean pages are evicted and re-read from disk |
//! | a background materializer (§6.3) | [`flush`] — one doublewrite batch, called by the housekeeper, or by ingest itself when the dirty bound is reached |
//!
//! # The invariant everything rests on
//!
//! **On-disk pages are exactly the replay of the log below the manifest's
//! materialized LSN.** Not "at least": a page ahead of that point would
//! break routing on resume. A heap insert names a segment, not a page, so
//! where it goes is decided by the segment's open page — and an open page
//! that already contains the record would send it to the next page, again.
//!
//! Three things keep the invariant:
//!
//! 1. A batch is one snapshot — the dirty pages and the ingested LSN, taken
//!    under one lock hold, at a record boundary — and its header records
//!    that LSN.
//! 2. The manifest advances to the batch's LSN only after the batch's pages
//!    are synced in their home files.
//! 3. Recovery *finishes* an interrupted batch before serving anything:
//!    with a valid batch in the doublewrite area, it restores every page
//!    whose home copy is missing or damaged, syncs, and records the LSN.
//!
//! # The flush protocol (§6.3)
//!
//! ```text
//! write batch → pg-dblwrite          sync
//! write images + records → home      sync          (pages durable)
//! write manifest (materialized = batch LSN)        (restart point durable)
//! report the retention holder, if configured        (§4.4 promise 5)
//! clear pg-dblwrite                  sync
//! ```
//!
//! A crash anywhere leaves the previous consistent state, the batch
//! half-installed with its doublewrite copy intact, or the batch complete —
//! and recovery tells these apart by checksum, never by position.
//!
//! # When the disk fails
//!
//! A failed sync is permanent (S19). Any I/O error during a flush marks the
//! scope failed for the life of this store instance: later flushes return
//! that error instead of building on unknown state. Reads keep working
//! from what is in memory and from checksum-validated disk. A scope whose
//! ingest meets a record it cannot apply — a log already truncated below
//! what it needs, a malformed record — fails the same way, loudly.

mod bg;
mod gate;
mod io;
mod layout;
mod redo;

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use cascade_rt_api::Rt;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::page_source::PageSource;
use cascade_storage_api::scope_admin::PageScopes;
use cascade_storage_api::types::{Lineage, LogChunk, PageImage, PageKey, ReaderId};
use cascade_storage_api::{
    BlockDevice, BlockHandle, CorruptionSite, FileName, FileId, KeyRef, OpCtx, RetentionHolder,
    StoreError, TenantContext,
};
use cascade_types::{
    AlignedBuf, DatabaseId, LocalBoxFuture, Lsn, PAGE_SIZE, PageNo, ScopeId, SegmentId,
};
use cascade_wal_format::{decode, DecodeError, WalRecord};

use crate::gate::Gate;
use crate::io::{
    home_is_current, io_err, open_cached, open_file, page_files, read_dw_batch, read_manifest,
    read_page, scan_high, write_bytes,
};
use crate::layout::{
    encode_dw_header, encode_manifest, encode_page_record, meta_file, page_file, parse_meta_file,
    parse_page_file, DwBatch, DwEntry, LayoutError, PageRecord, BLOCK, DBLWRITE_NAME,
    DW_MAX_HEADER_BLOCKS, MANIFEST_NAME, MANIFEST_TMP_NAME, PAGE_REC_LEN, PAGE_RECS_PER_BLOCK,
};

pub use bg::{BgConfig, BgStats};
pub use redo::{HeapInsertRedo, PageData, PageSet, RedoPlan, Route};

// ---------------------------------------------------------------------------
// Configuration and reports
// ---------------------------------------------------------------------------

/// Tunables. The defaults are starting values, to be tuned by benchmark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Pages kept in memory per scope. Clean pages beyond it are evicted
    /// and re-read from disk; dirty pages are never evicted. Zero keeps
    /// no clean page — every read past a flush goes to disk.
    pub cache_pages: usize,
    /// Ingest flushes the scope when this many pages are dirty. It bounds
    /// the store's memory for unflushed pages, and must fit one batch.
    pub max_dirty_pages: usize,
    /// Ingest flushes the scope when this many records sit in its redo
    /// chains (§6.2: chain memory is bounded — a single hot page's chain
    /// can grow while the chained-PAGE count stays low). The flush drains
    /// them; the background materializer is the design's own drainer.
    pub max_chain_records: usize,
    /// The doublewrite header region's size in 4 KiB blocks. Eight blocks
    /// describe 1363 pages; the batch is one snapshot, so this is also the
    /// largest flush.
    pub dw_header_blocks: usize,
    /// How much log one catch-up pull asks the log source for.
    pub read_chunk_bytes: usize,
    /// Whether to report the materialized LSN to the log store as this
    /// instance's retention value (§6.3). **Off by default**: once the
    /// page store is a holder, the log below its value reads as
    /// `Truncated`, and runtime recovery still reads the log from 0 to
    /// rebuild transaction state. Turn it on with that consumer in mind.
    pub report_retention: bool,
    /// The holder id written to the manifest when the store is first
    /// created; afterwards the manifest's own value is kept.
    pub instance: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            cache_pages: 4096,
            max_dirty_pages: 1024,
            max_chain_records: 8192,
            dw_header_blocks: 8,
            read_chunk_bytes: 1024 * 1024,
            report_retention: false,
            instance: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    DoublewriteHeaderOutOfRange,
    /// A dirty bound of zero would flush before every record.
    DirtyBoundBelowOne,
    /// A chain-record bound of zero would flush before every record.
    ChainRecordsBelowOne,
    DirtyPagesExceedDoublewrite,
    ReadChunkTooSmall,
}

impl ConfigError {
    fn message(self) -> &'static str {
        match self {
            ConfigError::DoublewriteHeaderOutOfRange => {
                "page store config: dw_header_blocks must be in 1..=64"
            }
            ConfigError::DirtyBoundBelowOne => {
                "page store config: max_dirty_pages must be at least 1"
            }
            ConfigError::ChainRecordsBelowOne => {
                "page store config: max_chain_records must be at least 1"
            }
            ConfigError::DirtyPagesExceedDoublewrite => {
                "page store config: max_dirty_pages exceeds the doublewrite capacity"
            }
            ConfigError::ReadChunkTooSmall => {
                "page store config: read_chunk_bytes must be at least one 4 KiB block"
            }
        }
    }
}

impl Config {
    /// The doublewrite header region's size in bytes.
    pub fn dw_header_len(&self) -> usize {
        self.dw_header_blocks * BLOCK
    }

    /// How many pages one flush can write.
    pub fn dw_capacity(&self) -> usize {
        layout::dw_capacity(self.dw_header_len())
    }

    /// Checks the values `open` depends on.
    pub fn validate(&self) -> Result<(), ConfigError> {
        // The upper bound is the most recovery will read from a batch
        // header, whatever a later configuration says.
        if self.dw_header_blocks == 0 || self.dw_header_blocks > DW_MAX_HEADER_BLOCKS {
            return Err(ConfigError::DoublewriteHeaderOutOfRange);
        }
        if self.max_dirty_pages == 0 {
            return Err(ConfigError::DirtyBoundBelowOne);
        }
        if self.max_chain_records == 0 {
            return Err(ConfigError::ChainRecordsBelowOne);
        }
        if self.max_dirty_pages > self.dw_capacity() {
            return Err(ConfigError::DirtyPagesExceedDoublewrite);
        }
        if self.read_chunk_bytes < BLOCK {
            return Err(ConfigError::ReadChunkTooSmall);
        }
        Ok(())
    }
}

/// What one [`PageStore::flush`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushOutcome {
    /// Nothing was dirty and the manifest already named the ingested LSN.
    Clean,
    /// Nothing was dirty, but the records since the last flush touched no
    /// page: the manifest now names the ingested LSN.
    Advanced {
        /// The LSN the manifest now records.
        materialized: Lsn,
    },
    /// One doublewrite batch landed.
    Flushed {
        /// Pages the batch wrote.
        pages: usize,
        /// The LSN the manifest now records.
        materialized: Lsn,
    },
}

/// What `open` found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenReport {
    /// A doublewrite batch had been interrupted by a crash and was
    /// completed.
    pub completed_batch: bool,
    /// Pages in that batch whose home copy was missing or damaged and was
    /// restored from the doublewrite copy.
    pub repaired_pages: usize,
    /// Page files of scopes the manifest no longer lists, removed.
    pub removed_orphan_files: usize,
}

/// A scope's progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeStats {
    /// On-disk pages are the replay of the log below this LSN.
    pub materialized: Lsn,
    /// In-memory pages are the replay of the log below this LSN.
    pub ingested: Lsn,
    /// The scope's durable LSN, as last seen in a log read.
    pub durable: Option<Lsn>,
    pub cached_pages: usize,
    pub dirty_pages: usize,
    /// `ingested − materialized`: the page store's lag (§6.2, FR-8) — how
    /// much durable log is not on disk yet.
    pub lag_bytes: u64,
    /// Pending redo-chain records against [`Config::max_chain_records`].
    pub chain_records: usize,
    /// Pages with pending chains against [`Config::max_dirty_pages`].
    pub chained_pages: usize,
    /// At the chain bound (background mode), or permanently because the
    /// scope's flush failed.
    pub paused: bool,
    /// The background scheduler has a running step for this scope.
    pub subscribed: bool,
    /// The last batch's page count (`FlushOutcome::Flushed`), 0 before one.
    pub last_batch_pages: usize,
    /// The last batch's materialized LSN, `Lsn(0)` before one.
    pub last_batch_lsn: Lsn,
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// An error that does not go away inside this store instance. `StoreError`
/// owns an `io::Error` and cannot be cloned, so the cause is kept in a
/// form that can be returned again on every later call.
#[derive(Debug, Clone)]
enum Sticky {
    Truncated {
        floor: Lsn,
    },
    Corruption {
        what: CorruptionSite,
    },
    Unsupported(&'static str),
    Io(String),
}

impl Sticky {
    /// The errors that make a scope's *ingest* permanently unable to
    /// proceed: the data it is asked to apply is gone or wrong.
    fn data(e: &StoreError) -> Option<Sticky> {
        match e {
            StoreError::Truncated { floor } => Some(Sticky::Truncated { floor: *floor }),
            StoreError::Corruption { what } => Some(Sticky::Corruption { what: *what }),
            StoreError::Unsupported(what) => Some(Sticky::Unsupported(what)),
            _ => None,
        }
    }

    /// The errors that make a scope's *flush* unable to proceed: its disk
    /// refused, or the manifest cannot be written.
    fn flush(e: &StoreError) -> Option<Sticky> {
        match e {
            StoreError::Io(err) => Some(Sticky::Io(err.to_string())),
            other => Sticky::data(other),
        }
    }

    fn store_error(&self) -> StoreError {
        match self {
            Sticky::Truncated { floor } => StoreError::Truncated { floor: *floor },
            Sticky::Corruption { what } => StoreError::Corruption { what: *what },
            Sticky::Unsupported(what) => StoreError::Unsupported(what),
            Sticky::Io(msg) => StoreError::Io(std::io::Error::other(msg.clone())),
        }
    }
}

/// A page's BASE image: the replay through the materialized LSN (§6.2's
/// chains carry everything since — `pages` never holds a page ahead of
/// its own materialization).
struct PageEntry {
    image: Vec<u8>,
    page_lsn: Lsn,
}

struct ScopeState {
    key: KeyRef,
    /// On-disk pages are exactly the replay of the log below this.
    materialized: Lsn,
    /// In-memory pages are exactly the replay of the log below this.
    ingested: Lsn,
    durable: Option<Lsn>,
    /// The per-page redo chains (§6.2): routed records the disk has not
    /// seen yet. A page's base image (in `pages`) is the replay through
    /// the materialized LSN; its chain carries everything since.
    chains: HashMap<PageKey, Vec<ChainRec>>,
    /// How many records sit in `chains` — the chain memory bound's
    /// counter (§6.2).
    chain_records: usize,
    pages: HashMap<PageKey, PageEntry>,
    /// Insertion order of `pages`' keys — the eviction queue. Dirty keys
    /// rotate to the back when they reach the front.
    order: VecDeque<PageKey>,
    dirty_count: usize,
    /// Each segment's highest page, in memory or on disk.
    high: HashMap<SegmentId, PageNo>,
    /// Each segment's number of page records on disk. A page at or past
    /// this count was never written.
    slots: HashMap<SegmentId, u32>,
    read_floors: HashMap<ReaderId, Lsn>,
    retention_reported: Option<Lsn>,
    ingest_failed: Option<Sticky>,
    flush_failed: Option<Sticky>,
    /// The background scheduler has a running step for this scope.
    subscribed: bool,
    /// At the chain bound (background mode): ingest is paused, the
    /// materializer must drain (§7). Set by the bound check; cleared by
    /// the drain epoch's resume scan. A paused scope with a failed flush
    /// stays paused (§7.4).
    paused: bool,
    /// When the current pending chains got their FIRST record — the
    /// materializer's oldest-first ordering across scopes (§6.2; LSNs
    /// cannot be compared across scopes, wall time can).
    head_since: Option<Instant>,
    /// The last advance-only manifest move (§6.1 item 4's rate limit).
    last_advance: Option<Instant>,
    /// The last batch's outcome, for the stats (FR-8).
    last_batch_pages: usize,
    last_batch_lsn: Lsn,
}

impl ScopeState {
    fn fresh(key: KeyRef, materialized: Lsn) -> Self {
        ScopeState {
            key,
            materialized,
            ingested: materialized,
            durable: None,
            chains: HashMap::new(),
            chain_records: 0,
            pages: HashMap::new(),
            order: VecDeque::new(),
            dirty_count: 0,
            high: HashMap::new(),
            slots: HashMap::new(),
            read_floors: HashMap::new(),
            retention_reported: None,
            ingest_failed: None,
            flush_failed: None,
            subscribed: false,
            paused: false,
            head_since: None,
            last_advance: None,
            last_batch_pages: 0,
            last_batch_lsn: Lsn(0),
        }
    }

    /// Over the pause bound (`chain_bound` pauses at `>=`, so resume is
    /// strictly inside): both counters at or below their resume marks.
    fn below_resume_mark(&self, cfg: &Config, resume_fraction: f32) -> bool {
        let mark = |bound: usize| (bound as f32 * resume_fraction) as usize;
        self.chain_records <= mark(cfg.max_chain_records)
            && self.chains.len() <= mark(cfg.max_dirty_pages)
    }
}

#[derive(Default)]
struct StoreState {
    scopes: HashMap<ScopeId, ScopeState>,
    /// Bumped by `open`, attach and detach (§4.3): the scheduler's cue to
    /// reconcile its slots against the attached set.
    scopes_gen: u64,
}

/// One pending record of a page's redo chain (§6.2): routed at ingest,
/// applied by the materializer or by a read's chain slice — never at
/// ingest. `end` is the record's end LSN (S17's stamp when applied);
/// `fill_len` is what the record costs the page's free space, the
/// routing cursor's delta over the base header.
#[derive(Clone)]
struct ChainRec {
    start: Lsn,
    end: Lsn,
    fill_len: usize,
    rec: WalRecord,
}

/// How far one ingest call got (§3's shared record path) — both the
/// pull path and the scheduler's push path end in one of these.
#[derive(Debug)]
pub(crate) enum Progress {
    /// Every record below `stop` (or the whole slice) is ingested.
    Done {
        ingested: Lsn,
    },
    /// The chain bound stopped ingest at a record boundary; nothing at
    /// or after `at` was ingested. Only in background mode (D1): inline
    /// mode flushes at the bound instead.
    Paused {
        at: Lsn,
    },
}

/// One page of a doublewrite batch.
struct BatchEntry {
    key: PageKey,
    image: Vec<u8>,
    page_lsn: Lsn,
    /// The END LSN of the LAST chain record the composed image carries —
    /// the page is materialized THROUGH it: the publish trims each page's
    /// live chain to entries starting at or after it.
    materialized_through: Lsn,
}

/// A flush's snapshot: everything is captured under one lock hold. The
/// chains are COPIED, not drained — ingest appending during the batch's
/// I/O lands in the live chain, a concurrent read composes base + the
/// full chain (fresher than the batch — never staler), and a failed
/// batch needs no restore: the publish trims exactly the copied prefix.
struct Snapshot {
    /// The scope's materialized LSN as of BEFORE this batch.
    materialized: Lsn,
    /// The scope's ingested LSN as of the copy's hold — the advance-only
    /// path's bound (no chains: nothing was withheld).
    ingested: Lsn,
    /// The LSN this batch COVERS: `ingested` capped at the lowest
    /// registered read floor (R4). The batch's records all end at or
    /// below it, it is what the doublewrite header records, and records
    /// above it stay pending in the live chains.
    covered: Lsn,
    /// Whether any chain holds a record past `covered` (floors binding
    /// with page records pending above them). The empty-batch branch may
    /// then only advance the manifest to `covered`: past it the records
    /// live only in memory, and a manifest above them would make a
    /// crash skip them for good.
    pending_past_cover: bool,
    batch: Vec<BatchEntry>,
}

/// What listing and measuring the page files found.
struct Measured {
    /// Every page file, as `(scope, segment, is a record file)`.
    data_files: Vec<(ScopeId, SegmentId, bool)>,
    /// For each segment of an attached scope that has a page file: whether
    /// its image file and its record file are present.
    present: HashMap<(ScopeId, SegmentId), (bool, bool)>,
}

/// A change to make to the manifest, applied in memory only once it is
/// durable.
#[derive(Debug, Clone, Copy, Default)]
struct Edit {
    materialized: Option<(ScopeId, Lsn)>,
    exclude: Option<ScopeId>,
}

/// A batch's page records to write, grouped by the 4 KiB record block they
/// share: `(segment, block index)` → `(slot in the block, record)`.
type RecordWrites = HashMap<(SegmentId, usize), Vec<(usize, [u8; PAGE_REC_LEN])>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn crc(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

fn manifest_damage() -> StoreError {
    StoreError::Corruption {
        what: CorruptionSite::Manifest,
    }
}

fn page_damage(scope: ScopeId, page: PageKey) -> StoreError {
    StoreError::Corruption {
        what: CorruptionSite::Page { scope, page },
    }
}

fn log_damage(scope: ScopeId, at: Lsn) -> StoreError {
    StoreError::Corruption {
        what: CorruptionSite::LogFrame { scope, at },
    }
}

fn decode_error(e: DecodeError, scope: ScopeId, at: Lsn) -> StoreError {
    match e {
        // The record's CRC passed but its payload is not what its type
        // promises: only a buggy encoder produces that.
        DecodeError::Corruption => log_damage(scope, at),
        // A newer build wrote this. Named, not called damage — and not
        // skipped: the store cannot know whether the record touches a page.
        DecodeError::UnknownRecordType(_) => {
            StoreError::Unsupported("a WAL record type this page store does not know")
        }
        DecodeError::UnknownRecordVersion(_) => {
            StoreError::Unsupported("a WAL record version this page store does not read")
        }
    }
}

/// Drops pages past `cap`, oldest first. `keep` is never dropped — the
/// page a caller has just loaded. A page with a PENDING CHAIN keeps its
/// base: the chain applies over that exact base at materialization, and
/// re-reading it from disk would only cost an I/O (the base is durable —
/// evicting it is safe, just not free). A queue of only chained pages
/// ends the sweep.
fn evict(s: &mut ScopeState, cap: usize, keep: Option<PageKey>) {
    let mut scanned = 0usize;
    while s.pages.len() > cap && scanned < s.order.len() {
        let Some(key) = s.order.pop_front() else {
            break;
        };
        match s.pages.get(&key) {
            Some(_) if s.chains.contains_key(&key) || Some(key) == keep => {
                s.order.push_back(key);
                scanned += 1;
            }
            Some(_) => {
                s.pages.remove(&key);
                scanned = 0;
            }
            None => scanned = 0,
        }
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

/// The page store over a [`BlockDevice`] and a [`LogSource`]. One per
/// process, shared by every core; created with [`PageStore::open`].
///
/// Three async gates, always taken in this order or not at all — which is
/// what rules out a cycle:
///
/// ```text
/// ingest gate (per scope) → flush gate → home gate
/// ```
///
/// Ingest takes the flush gate when backpressure makes it flush; scope
/// administration takes all three. A plain `flush` takes only the flush
/// gate and the home gate. The state lock is a `std::sync::Mutex` that is
/// never held across an `await`, so it is never held while a gate is.
pub struct PageStore<D: BlockDevice, P: RedoPlan> {
    dev: Arc<D>,
    log: Arc<dyn LogSource>,
    plan: P,
    config: Config,
    state: Mutex<StoreState>,
    /// Serializes flushes: the doublewrite area holds one batch, and a
    /// scope's batches must land in order (an older snapshot overwriting a
    /// newer one would regress its pages behind the manifest's back).
    flush_gate: Gate,
    /// Serializes the home-file phase of a flush against lazy page reads:
    /// a page record is 64 bytes inside a shared 4 KiB block, so a read of
    /// one page's record can meet another page's record being rewritten.
    home_gate: Gate,
    ingest_gates: Mutex<HashMap<ScopeId, Arc<Gate>>>,
    /// The holder id from the manifest.
    instance: u64,
    batch_seq: Mutex<u64>,
    open_report: OpenReport,
    /// The background tasks' shared state — `Some` once [`PageStore::start`]
    /// ran (§8). The mode flag of D1/§7.1: the chain bound pauses when
    /// this is set, inline-flushes when not.
    bg: OnceLock<Arc<bg::BgShared>>,
    /// The runtime the tasks were spawned with; also the store's clock
    /// (`head_since`, the advance rate limit) once started.
    rt: OnceLock<Arc<dyn Rt>>,
    /// TEST ONLY: runs between snapshot's chain copy and its composition —
    /// the exact window where a concurrent ingest must not be covered by
    /// the batch header's LSN (R1). The production build has no hook.
    #[cfg(any(test, feature = "test-hooks"))]
    post_copy_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// TEST ONLY: runs after a batch's install and BEFORE its chain trim
    /// and base-cache update — on the pre-fix order that window sits
    /// outside the home gate with slots advanced and the chain
    /// untrimmed, and a route run from it mis-counts the fill (R2). The
    /// production build has no hook.
    #[cfg(any(test, feature = "test-hooks"))]
    post_install_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl<D: BlockDevice, P: RedoPlan> PageStore<D, P> {
    /// Opens the store on `dev`: reads the manifest, finishes an
    /// interrupted doublewrite batch, checks every attached scope's page
    /// files against the manifest, and sweeps orphans.
    ///
    /// Refuses, with `Corruption`, rather than open onto state it cannot
    /// vouch for: page files without a manifest (the LSN they are a replay
    /// through is unknown), or a listed segment whose files have gone
    /// missing (the log that would rebuild them may be gone too).
    pub async fn open(
        dev: Arc<D>,
        log: Arc<dyn LogSource>,
        plan: P,
        config: Config,
    ) -> Result<Arc<Self>, StoreError> {
        config
            .validate()
            .map_err(|e| StoreError::Unsupported(e.message()))?;
        let mut store = Self {
            dev,
            log,
            plan,
            config,
            state: Mutex::new(StoreState::default()),
            flush_gate: Gate::default(),
            home_gate: Gate::default(),
            ingest_gates: Mutex::new(HashMap::new()),
            instance: 0,
            batch_seq: Mutex::new(0),
            open_report: OpenReport::default(),
            bg: OnceLock::new(),
            rt: OnceLock::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            post_copy_hook: Mutex::new(None),
            #[cfg(any(test, feature = "test-hooks"))]
            post_install_hook: Mutex::new(None),
        };
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);
        store.recover(&ctx).await?;
        Ok(Arc::new(store))
    }

    /// Starts the background scheduler and the background materializer on
    /// the calling core, through `rt` (§8.1). Called once, after `open`; a
    /// second call is refused. Every scope recovered by `open` is
    /// subscribed from its ingested LSN by the scheduler's first
    /// reconcile — no recovery change (FR-7, §9).
    ///
    /// While the tasks run, the chain bound pauses ingest instead of
    /// flushing inline (§7.1): a store without `start` — unit tests,
    /// tools — keeps today's inline behavior.
    pub fn start(self: &Arc<Self>, rt: Arc<dyn Rt>, cfg: BgConfig) -> Result<(), StoreError>
    where
        D: 'static,
        P: 'static,
    {
        cfg.validate()
            .map_err(|e| StoreError::Unsupported(e.message()))?;
        let shared = Arc::new(bg::BgShared::new(cfg.clone()));
        if self.bg.set(shared.clone()).is_err() {
            return Err(StoreError::Unsupported(
                "the page store background tasks are already started",
            ));
        }
        let task_rt = rt.clone();
        let _ = self.rt.set(rt);
        {
            // Any value different from a fresh scheduler's 0 triggers the
            // first reconcile, which subscribes every recovered scope.
            self.st().scopes_gen += 1;
        }
        // Both tasks hold the store WEAKLY (§8.2) and never a strong
        // handle while parked; `Drop` wakes them because an idle task has
        // no timer that would otherwise notice.
        task_rt.spawn_local(Box::pin(bg::scheduler_task(
            Arc::downgrade(self),
            shared.clone(),
            task_rt.clone(),
            cfg.clone(),
        )));
        task_rt.spawn_local(Box::pin(bg::materializer_task(
            Arc::downgrade(self),
            shared,
            task_rt.clone(),
            cfg,
        )));
        self.bg.get().unwrap().wake_sched();
        Ok(())
    }

    /// Store-wide background counters (§10). All zeros (and nothing
    /// "running") before `start`.
    pub fn bg_stats(&self) -> BgStats {
        self.bg.get().map_or(BgStats::default(), |bg| bg.stats.load())
    }

    /// The background shared state, once started.
    pub(crate) fn bg(&self) -> Option<&Arc<bg::BgShared>> {
        self.bg.get()
    }

    /// The store's clock: the tasks' runtime once started, wall time
    /// before it (only `head_since` ordering and the advance rate limit
    /// read it, and only the background mode acts on them).
    pub(crate) fn now(&self) -> Instant {
        self.rt.get().map(|rt| rt.now()).unwrap_or_else(Instant::now)
    }

    /// What `open` found and did.
    pub fn open_report(&self) -> OpenReport {
        self.open_report
    }

    /// TEST ONLY (R1): arms the post-chain-copy hook. Fires once.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_post_copy_hook(&self, hook: Option<Box<dyn FnOnce() + Send>>) {
        *lock(&self.post_copy_hook) = hook;
    }

    /// TEST ONLY (R2): arms the post-install hook. Fires once.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_post_install_hook(&self, hook: Option<Box<dyn FnOnce() + Send>>) {
        *lock(&self.post_install_hook) = hook;
    }

    /// The configuration the store was opened with.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// A scope's progress.
    pub fn stats(&self, scope: ScopeId) -> Result<ScopeStats, StoreError> {
        let st = lock(&self.state);
        let s = Self::scope(&st, scope)?;
        Ok(ScopeStats {
            materialized: s.materialized,
            ingested: s.ingested,
            durable: s.durable,
            cached_pages: s.pages.len(),
            dirty_pages: s.dirty_count,
            lag_bytes: s.ingested.0.saturating_sub(s.materialized.0),
            chain_records: s.chain_records,
            chained_pages: s.chains.len(),
            paused: s.paused,
            subscribed: s.subscribed,
            last_batch_pages: s.last_batch_pages,
            last_batch_lsn: s.last_batch_lsn,
        })
    }

    fn st(&self) -> MutexGuard<'_, StoreState> {
        lock(&self.state)
    }

    fn scope(st: &StoreState, scope: ScopeId) -> Result<&ScopeState, StoreError> {
        st.scopes
            .get(&scope)
            .ok_or(StoreError::UnknownScope(scope))
    }

    fn scope_mut(st: &mut StoreState, scope: ScopeId) -> Result<&mut ScopeState, StoreError> {
        st.scopes
            .get_mut(&scope)
            .ok_or(StoreError::UnknownScope(scope))
    }

    fn ingest_gate(&self, scope: ScopeId) -> Arc<Gate> {
        lock(&self.ingest_gates)
            .entry(scope)
            .or_insert_with(|| Arc::new(Gate::default()))
            .clone()
    }

    /// The scope's page set, as offered to the plan's route.
    fn pages(&self, scope: ScopeId) -> Pages<'_, D, P> {
        Pages {
            store: self,
            scope,
        }
    }

    // -- ingest -------------------------------------------------------------

    /// Ingests the scope's durable log at least through `up_to`, without
    /// reading a page. For a housekeeper that wants the page store caught
    /// up before a read misses on it.
    pub async fn catch_up(&self, ctx: &OpCtx<'_>, scope: ScopeId, up_to: Lsn) -> Result<(), StoreError> {
        Self::scope(&self.st(), scope)?;
        self.ingest_to(ctx, scope, up_to).await
    }

    /// Ingests through `up_to` under the scope's ingest gate.
    ///
    /// The gate is what keeps a record from being applied twice: two cores
    /// catching the same scope up would otherwise both route the same
    /// record, and the second would find a fill cursor already past it.
    ///
    /// A scope whose ingest has failed refuses every call, even one below
    /// the LSN it reached: its pages are still consistent up to there, but
    /// a scope that half-works hides the failure it needs to report.
    ///
    /// In background mode (§7.1) a turn that hits the chain bound pauses:
    /// the ingest gate is RELEASED and the caller waits for the
    /// materializer's drain epoch (§7.3 — never waiting while holding a
    /// gate), then continues from `ingested`. Inline mode flushes inside
    /// the bound check, as always.
    async fn ingest_to(&self, ctx: &OpCtx<'_>, scope: ScopeId, up_to: Lsn) -> Result<(), StoreError> {
        {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            if let Some(failed) = &s.ingest_failed {
                return Err(failed.store_error());
            }
            if s.ingested >= up_to {
                // `ingested` only ever advances over records the log source
                // called durable, so `up_to` is at or below the durable LSN.
                return Ok(());
            }
        }
        let gate = self.ingest_gate(scope);
        loop {
            enum Turn {
                Done,
                Paused,
            }
            let turn = {
                let _ingesting = gate.lock().await;
                {
                    let st = self.st();
                    let s = Self::scope(&st, scope)?;
                    if let Some(failed) = &s.ingest_failed {
                        return Err(failed.store_error());
                    }
                    if s.ingested >= up_to {
                        return Ok(());
                    }
                }
                match self.ingest(ctx, scope, up_to).await {
                    Ok(Progress::Done { .. }) => Turn::Done,
                    Ok(Progress::Paused { .. }) => Turn::Paused,
                    Err(e) => {
                        self.note_ingest_failure(scope, &e);
                        return Err(e);
                    }
                }
            };
            match turn {
                Turn::Done => return Ok(()),
                // The bound marked the scope urgent already; wait for the
                // drain, then re-take the gate and continue from `ingested`.
                Turn::Paused => {
                    self.wait_drain(scope).await?;
                }
            }
        }
    }

    fn note_ingest_failure(&self, scope: ScopeId, e: &StoreError) {
        if let Some(sticky) = Sticky::data(e) {
            let mut st = self.st();
            if let Some(s) = st.scopes.get_mut(&scope) {
                s.ingest_failed.get_or_insert(sticky);
            }
        }
    }

    /// The drain wait (§7.3), after the log store's waiter protocol:
    /// check the exit conditions, register the waker for the NEXT drain
    /// epoch, park. The check and the registration are ordered by the
    /// waiter list's lock, which the bump holds while it wakes — no lost
    /// wakeup. Exits: the scope resumed (below the resume mark), its
    /// flush failed (a final answer, §7.4), the scope is gone, or the
    /// store stopped.
    async fn wait_drain(&self, scope: ScopeId) -> Result<(), StoreError> {
        let Some(bg) = self.bg() else {
            return Ok(()); // inline mode never pauses
        };
        loop {
            if bg.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                return Err(StoreError::Unsupported("the page store stopped"));
            }
            let seen = bg.drain_epoch.load(std::sync::atomic::Ordering::Acquire);
            enum Now {
                Drained,
                Failed(Sticky),
                Gone,
                Wait,
            }
            let now = {
                let st = self.st();
                match st.scopes.get(&scope) {
                    None => Now::Gone,
                    Some(s) => match &s.flush_failed {
                        Some(failed) => Now::Failed(failed.clone()),
                        None if !s.paused => Now::Drained,
                        None => Now::Wait,
                    },
                }
            };
            match now {
                Now::Drained => return Ok(()),
                Now::Failed(failed) => return Err(failed.store_error()),
                Now::Gone => return Err(StoreError::UnknownScope(scope)),
                Now::Wait => {}
            }
            // Any wake after registering re-runs the checks above (M3):
            // detach and `Drop` wake the waiters without moving the epoch,
            // and re-registering on such a wake would park a reader of a
            // detached scope forever.
            let mut registered = false;
            std::future::poll_fn(|cx| {
                if registered {
                    return std::task::Poll::Ready(());
                }
                let mut ws = lock(&bg.drain_waiters);
                if bg.drain_epoch.load(std::sync::atomic::Ordering::Acquire) != seen {
                    return std::task::Poll::Ready(());
                }
                ws.push((seen, cx.waker().clone()));
                registered = true;
                std::task::Poll::Pending
            })
            .await;
        }
    }

    /// Marks the scope paused at the chain bound and makes it urgent
    /// materializer work (§7.1). Called from the bound check under the
    /// scope's ingest gate — the pause itself does no I/O and holds no
    /// gate past the check.
    fn pause_scope(&self, scope: ScopeId) {
        let Some(bg) = self.bg() else { return };
        if let Some(s) = self.st().scopes.get_mut(&scope) {
            s.paused = true;
        }
        bg.stats.pauses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        bg.mark_urgent(scope);
    }

    /// The drain epoch bump (§7.3, batch step 10): after every batch —
    /// success or failure — paused scopes below the resume mark go back
    /// to the scheduler, and every drain waiter wakes to re-check. The
    /// resume marks clear BEFORE the wake: a woken waiter of a resumed
    /// scope sees it in the same wake.
    pub(crate) fn bump_drain(&self) {
        let Some(bg) = self.bg() else { return };
        let mut resumed = Vec::new();
        {
            let st = self.st();
            for (scope, s) in st.scopes.iter() {
                if s.paused
                    && s.flush_failed.is_none()
                    && s.below_resume_mark(&self.config, bg.cfg.resume_fraction)
                {
                    resumed.push(*scope);
                }
            }
        }
        for scope in &resumed {
            if let Some(s) = self.st().scopes.get_mut(scope) {
                s.paused = false;
            }
            bg.stats.resumes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The epoch moves AFTER the state it announces (M2): a waiter that
        // read the old epoch and then saw `paused` still set is either
        // registered before the take below (and woken), or sees the new
        // epoch when it tries to register. Bumping first left a window
        // where it read the new epoch, saw the old state, and registered
        // after the take — parked until some later batch.
        let waiters = {
            let mut ws = lock(&bg.drain_waiters);
            bg.drain_epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            std::mem::take(&mut *ws)
        };
        for (_, w) in waiters {
            w.wake();
        }
        for scope in resumed {
            bg.queue(scope);
        }
    }

    /// The chunk checks both ingest paths share (§4.4 promises 1–2):
    /// contiguity at `from`, and nothing served past the durable LSN the
    /// chunk itself reports.
    fn check_chunk(&self, scope: ScopeId, from: Lsn, chunk: &LogChunk) -> Result<(), StoreError> {
        if chunk.start != from || chunk.end.0 != chunk.start.0 + chunk.bytes.len() as u64 {
            return Err(log_damage(scope, from));
        }
        if chunk.end > chunk.durable {
            return Err(log_damage(scope, chunk.durable));
        }
        Ok(())
    }

    /// The pull path (§3): `get_page` and `catch_up` reach here through
    /// `ingest_to`, which holds the scope's ingest gate. Pulls chunks from
    /// the log until the scope has ingested through `up_to`, handing each
    /// to the shared record path.
    async fn ingest(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        up_to: Lsn,
    ) -> Result<Progress, StoreError> {
        let read_max = self.config.read_chunk_bytes;
        loop {
            let from = Self::scope(&self.st(), scope)?.ingested;
            let chunk = self.log.read_log(ctx, scope, from, read_max).await?;
            self.check_chunk(scope, from, &chunk)?;
            Self::scope_mut(&mut self.st(), scope)?.durable = Some(chunk.durable);
            if chunk.bytes.is_empty() {
                if up_to > chunk.durable {
                    // Nothing above the durable LSN is ever applied
                    // (§4.5 promise 2).
                    return Err(StoreError::BeyondDurable {
                        durable: chunk.durable,
                    });
                }
                // `from` is below the durable LSN, yet nothing is there.
                return Err(log_damage(scope, from));
            }
            match self
                .ingest_records(ctx, scope, chunk.start, &chunk.bytes, Some(up_to))
                .await?
            {
                Progress::Done { ingested } if ingested >= up_to => {
                    return Ok(Progress::Done { ingested });
                }
                // The chunk can run past `up_to` and stop short of it: the
                // log source serves whole records up to *its* durable LSN,
                // so pull the next chunk.
                Progress::Done { .. } => {}
                Progress::Paused { at } => return Ok(Progress::Paused { at }),
            }
        }
    }

    /// The shared record path (§3): processes `bytes` (which start at the
    /// record boundary `from`) record by record until the bytes end, until
    /// `stop` (this request's end), or until the chain bound pauses it —
    /// background mode only. A record's effects land in ONE state-lock
    /// hold (its chain entry pushed and `ingested` moved to its end
    /// together), which is what makes dropping the rest of a chunk safe
    /// at any record boundary: `ingested` is always on one, and every
    /// chain entry below it is present.
    ///
    /// Overlap (§3): a reader may have pulled past the chunk's start —
    /// records below the scope's `ingested` are skipped, and the slice
    /// must then begin exactly on a record boundary or the log is
    /// damaged. Both paths hold the scope's ingest gate, so there is
    /// never more than one ingester per scope (FR-3).
    async fn ingest_records(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        from: Lsn,
        bytes: &[u8],
        stop: Option<Lsn>,
    ) -> Result<Progress, StoreError> {
        let mut at = 0usize;
        let ingested = Self::scope(&self.st(), scope)?.ingested;
        if ingested >= Lsn(from.0 + bytes.len() as u64) {
            // The whole chunk is behind the reader's pull: nothing to do.
            // The push path drops its subscription and resubscribes from
            // `ingested`, so it stops re-reading log a reader consumed.
            return Ok(Progress::Done { ingested });
        }
        if ingested > from {
            at = (ingested.0 - from.0) as usize;
            // A record must start exactly at `ingested`; a decode that
            // fails there means the offset is not a record boundary, and
            // both LSNs are record boundaries of the same log — damage.
            if decode(&bytes[at..]).is_err() {
                return Err(log_damage(scope, ingested));
            }
        }
        while at < bytes.len() {
            let start = Lsn(from.0 + at as u64);
            if let Some(stop) = stop {
                if start >= stop {
                    // The request's end — and the LAST chance for the
                    // chain bound: the records just chained count too.
                    return self.bound_exit(ctx, scope, start).await;
                }
            }
            let decoded = match decode(&bytes[at..]) {
                Ok(d) => d,
                Err(e) => return Err(decode_error(e, scope, start)),
            };
            let end = Lsn(start.0 + decoded.total as u64);
            if let Some(stop) = stop {
                if end > stop {
                    // `stop` falls inside this record. Nothing of it is
                    // applied, and `ingested` stays at its start: the
                    // scope is left on a record boundary.
                    return Err(StoreError::NotRecordBoundary { at: stop });
                }
            }
            // Backpressure, at a record boundary — so a flush takes a
            // snapshot of a consistent state. A pending chain is the
            // dirty state (§6.2): the materializer drains it.
            if self.chain_bound(ctx, scope).await? {
                return Ok(Progress::Paused { at: start });
            }
            let routed = self.plan.route(&self.pages(scope), &decoded.record, start).await?;
            let mut wake_mat = false;
            let mut page_neutral = false;
            {
                let mut st = self.st();
                let s = Self::scope_mut(&mut st, scope)?;
                s.ingested = end;
                if let Some(r) = routed {
                    let chain = s.chains.entry(r.page).or_default();
                    let first = chain.is_empty();
                    chain.push(ChainRec {
                        start,
                        end,
                        fill_len: r.fill_len,
                        rec: decoded.record,
                    });
                    s.chain_records += 1;
                    if first {
                        // The page's first pending record: the chain
                        // is the dirty state now.
                        s.dirty_count += 1;
                        // §6.1: the materializer learns of the first
                        // chain promptly — it was parked with no timer.
                        wake_mat = self.bg().is_some();
                        if s.head_since.is_none() {
                            s.head_since = Some(self.now());
                        }
                    }
                    if r.fill_len > 0 {
                        // Routing named a page: it may be a fresh one,
                        // and the next record's cursor starts after it.
                        s.high
                            .entry(r.page.segment)
                            .and_modify(|h| *h = (*h).max(r.page.page_no))
                            .or_insert(r.page.page_no);
                    }
                } else {
                    page_neutral = true;
                }
                // §6.1 item 2, the soft watermark: once the chains sit at
                // half a bound, materialize before the pause is ever hit.
                if let Some(bg) = self.bg() {
                    let soft_records =
                        (self.config.max_chain_records as f32 * bg.cfg.soft_fraction) as usize;
                    let soft_pages =
                        (self.config.max_dirty_pages as f32 * bg.cfg.soft_fraction) as usize;
                    if s.chain_records >= soft_records || s.chains.len() >= soft_pages {
                        wake_mat = true;
                    }
                }
            }
            // §6.1 item 4: a page-neutral record may be all the progress
            // there is (a closed-timestamp heartbeat on an idle scope) —
            // the materializer parks with no timer, so the scheduler's
            // advance tells it to re-check the advance deadline. The rate
            // limit itself lives in `last_advance`: a wake is not a batch.
            if page_neutral && self.bg().is_some() {
                wake_mat = true;
            }
            if wake_mat {
                if let Some(bg) = self.bg() {
                    bg.wake_mat();
                }
            }
            at += decoded.total;
        }
        // The chunk's end — same last-chance bound check.
        let start = Lsn(from.0 + at as u64);
        let r = self.bound_exit(ctx, scope, start).await;
        r
    }

    /// The last-chance bound check at an ingest exit: inline mode flushes
    /// (today's behavior); background mode pauses the scope (D1).
    async fn bound_exit(&self, ctx: &OpCtx<'_>, scope: ScopeId, at: Lsn) -> Result<Progress, StoreError> {
        if self.chain_bound(ctx, scope).await? {
            return Ok(Progress::Paused { at });
        }
        Ok(Progress::Done { ingested: at })
    }

    /// §6.2's chain-memory bound: ingest backpressure when the pending
    /// chains cross it. TWO bounds, because either alone can miss: a hot
    /// PAGE-set trips the page count, and a single hot PAGE's chain —
    /// whose record count grows while the chained-page count stays at
    /// one — trips the record count. Checked per record AND at the
    /// ingest loop's exits: the last records of a run count too.
    ///
    /// Returns PAUSED when background mode stopped ingest at this record
    /// boundary (D1: pause, wake the materializer as urgent); the caller
    /// drops the rest of its chunk. Inline mode flushes here and proceeds
    /// (the fallback of §7.1 — a store without `start`).
    /// Admission (§7.2) is the empty-chain check: a record is always
    /// admitted when the scope has no chains, so a record that alone
    /// exceeds a bound cannot pause forever.
    async fn chain_bound(&self, ctx: &OpCtx<'_>, scope: ScopeId) -> Result<bool, StoreError> {
        let (pages_pending, records_pending) = {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            (s.chains.len(), s.chain_records)
        };
        let over = pages_pending >= self.config.max_dirty_pages
            || records_pending >= self.config.max_chain_records;
        if !over {
            return Ok(false);
        }
        if self.bg().is_some() {
            if pages_pending == 0 {
                return Ok(false); // admission: no chains, the record goes in
            }
            self.pause_scope(scope);
            return Ok(true);
        }
        self.flush(ctx, scope).await?;
        Ok(false)
    }

    /// The push path's record processing (§3, the scheduler's step): the
    /// same checks and the same shared record path as the pull path,
    /// under the scope's ingest gate (the step holds it).
    pub(crate) async fn ingest_pushed(
        &self,
        scope: ScopeId,
        chunk: LogChunk,
    ) -> Result<Progress, StoreError> {
        {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            if let Some(failed) = &s.ingest_failed {
                return Err(failed.store_error());
            }
            // The push path's contiguity half (the pull path passes the
            // scope's ingested as `from`; here the comparison needs
            // saying): a chunk that STARTS past what the scope already
            // ingested skips records — a gap. At-or-before is the
            // overlap case, which `ingest_records` skips. The durable
            // bookkeeping below happens only after `check_chunk` passes:
            // a malformed chunk must not advance `stats.durable`.
            if chunk.start > s.ingested {
                return Err(log_damage(scope, s.ingested));
            }
        }
        self.check_chunk(scope, chunk.start, &chunk)?;
        Self::scope_mut(&mut self.st(), scope)?.durable = Some(chunk.durable);
        if chunk.bytes.is_empty() {
            let ingested = Self::scope(&self.st(), scope)?.ingested;
            return Ok(Progress::Done { ingested });
        }
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);
        match self
            .ingest_records(&ctx, scope, chunk.start, &chunk.bytes, None)
            .await
        {
            Ok(progress) => Ok(progress),
            Err(e) => {
                self.note_ingest_failure(scope, &e);
                Err(e)
            }
        }
    }

    /// The scope's page, in memory if it is cached, otherwise from disk.
    async fn page_data(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        key: PageKey,
    ) -> Result<Option<PageData>, StoreError> {
        if let Some(cached) = self.cached(scope, key)? {
            return Ok(Some(cached));
        }
        self.load_from_disk(ctx, scope, key).await
    }

    fn cached(&self, scope: ScopeId, key: PageKey) -> Result<Option<PageData>, StoreError> {
        let st = self.st();
        Ok(Self::scope(&st, scope)?
            .pages
            .get(&key)
            .map(|e| PageData {
                image: e.image.clone(),
                page_lsn: e.page_lsn,
            }))
    }

    /// Reads a page from disk and caches it, if it was ever written.
    async fn load_from_disk(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        key: PageKey,
    ) -> Result<Option<PageData>, StoreError> {
        {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            if s.pages.contains_key(&key) || s.slots.get(&key.segment).copied().unwrap_or(0) <= key.page_no
            {
                // Cached, or past every record the sidecar holds: never
                // written.
                return Ok(s.pages.get(&key).map(|e| PageData {
                    image: e.image.clone(),
                    page_lsn: e.page_lsn,
                }));
            }
        }
        let _home = self.home_gate.lock().await;
        if let Some(cached) = self.cached(scope, key)? {
            return Ok(Some(cached));
        }
        let handle = self.dev.local();
        let Some(loaded) = read_page(&*handle, ctx, scope, key).await? else {
            return Ok(None);
        };
        let mut st = self.st();
        let s = Self::scope_mut(&mut st, scope)?;
        // A reader that raced another core's load must not overwrite what
        // that core cached: the disk copy is the older one.
        if let Entry::Vacant(entry) = s.pages.entry(key) {
            entry.insert(PageEntry {
                image: loaded.image.clone(),
                page_lsn: loaded.page_lsn,
            });
            s.order.push_back(key);
            evict(s, self.config.cache_pages, Some(key));
        }
        Ok(Some(loaded))
    }

    // -- reads --------------------------------------------------------------

    async fn get_page_inner(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        key: PageKey,
        at_lsn: Lsn,
    ) -> Result<PageImage, StoreError> {
        Self::scope(&self.st(), scope)?;
        self.ingest_to(ctx, scope, at_lsn).await?;
        // §6.4: the base image (cache or disk; a page no record has EVER
        // touched has none — its base is zeros, §4.5 promise 4) plus the
        // page's pending chain records that start at or above the image's
        // page LSN and end at or below `at_lsn` — applied to a COPY, never
        // cached: materialization is the background task's job, so a read
        // never changes disk state.
        //
        // The base and its chain are read under ONE lock hold, and the
        // pair is retried until CONSISTENT: a flush's publish folds the
        // chain prefix into the base atomically (the base advances and the
        // chain trims in the same lock hold) — a read that took the old
        // base before the publish and the trimmed chain after it would
        // compose old-base + suffix and silently MISS the records the
        // install folded in. The consistency predicate: every chain record
        // lies entirely at or after the base's stamp (base.page_lsn ≤ the
        // first chain start — contiguity makes them equal).
        let (composed, page_lsn) = loop {
            // Warm the cache first (a disk load takes the home gate and
            // may race a publish; the retry below re-reads both halves).
            let warmed = self.page_data(ctx, scope, key).await?;
            let (base, chain, may_be_on_disk) = {
                let st = self.st();
                let s = Self::scope(&st, scope)?;
                (
                    s.pages.get(&key).map(|e| PageData {
                        image: e.image.clone(),
                        page_lsn: e.page_lsn,
                    }),
                    s.chains.get(&key).cloned().unwrap_or_default(),
                    s.slots.get(&key.segment).copied().unwrap_or(0) > key.page_no,
                )
            };
            // A base that is absent although the page may be on disk was
            // evicted by another core between the warm-up above and this
            // hold (M1): composing it as zeros would serve a silently empty
            // page. Not consistent — retry, which reloads it.
            // (A warm-up that found nothing is a final answer — the disk
            // holds no record for this page — and zeros are right.)
            let consistent = !(base.is_none() && may_be_on_disk && warmed.is_some())
                && chain
                    .first()
                    .map_or(true, |e| e.start >= base.as_ref().map_or(Lsn(0), |b| b.page_lsn));
            if !consistent {
                // A publish raced the split read: retry. One cooperative
                // yield first, as `routing_cursor`'s retry does — the
                // publishing task re-queues this one when it releases the
                // lock, and a bare spin would burn the executor.
                YieldNow { yielded: false }.await;
                continue;
            }
            let mut composed = base.unwrap_or_else(PageData::zero);
            if composed.page_lsn > at_lsn {
                // The base image is newer than the moment asked for — the
                // chains cannot reach backwards (§6.5's versions are where
                // that answer comes from, later). `TooOld`, never a
                // silently newer answer (§4.5 promise 5). Consistent, so
                // the answer is final.
                let oldest = Self::scope(&self.st(), scope)?.ingested;
                return Err(StoreError::TooOld { oldest });
            }
            let mut page_lsn = composed.page_lsn;
            for e in &chain {
                if e.start >= composed.page_lsn && e.end <= at_lsn {
                    self.plan
                        .apply_to_image(&mut composed, &e.rec, e.start, scope, key)?;
                    page_lsn = e.end;
                }
            }
            break (composed, page_lsn);
        };
        let mut buf = AlignedBuf::zeroed(PAGE_SIZE);
        buf.as_mut_slice().copy_from_slice(&composed.image);
        Ok(PageImage {
            buf,
            page_lsn,
        })
    }

    // -- flush --------------------------------------------------------------

    /// Writes the scope's dirty pages to disk through one doublewrite
    /// batch, records the LSN they reflect, and — if configured — reports
    /// it to the log store. Ingest calls this itself when the dirty bound
    /// is reached, so a store nobody flushes still bounds its memory.
    pub async fn flush(&self, ctx: &OpCtx<'_>, scope: ScopeId) -> Result<FlushOutcome, StoreError> {
        {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            if let Some(failed) = &s.flush_failed {
                return Err(failed.store_error());
            }
        }
        let _flushing = self.flush_gate.lock().await;

        let snapshot = match self.snapshot(ctx, scope).await {
            Ok(snapshot) => snapshot,
            // The refusal marked the scope failed (a sticky answer);
            // waiters wake to it instead of hanging (§7.3).
            Err(e) => {
                self.bump_drain();
                return Err(e);
            }
        };
        if let Some(failed) = &Self::scope(&self.st(), scope)?.flush_failed {
            // A flush that held the gate before this one failed.
            return Err(failed.store_error());
        }
        if snapshot.batch.is_empty() {
            if snapshot.materialized == snapshot.ingested {
                self.report_retention(ctx, scope).await?;
                return Ok(FlushOutcome::Clean);
            }
            // No page carries a pending chain BELOW `covered`, so every
            // page's last change at or below it is on disk. Past it —
            // when floors bind — records live only in the chains, and a
            // manifest above them would let a crash skip them for good:
            // the manifest moves to `covered`, never to the raw
            // ingested. With no floors binding, `covered` IS the
            // ingested LSN (page-neutral records — commits, heartbeats —
            // advance it without chains; this is their flush).
            let advance_to = if snapshot.pending_past_cover {
                snapshot.covered
            } else {
                snapshot.ingested
            };
            if advance_to == snapshot.materialized {
                // Nothing to advance (a floor has held `covered` here
                // since the last flush): no manifest write, no I/O — the
                // materializer's cadence must not turn into a
                // manifest-write loop while a floor pins the scope.
                self.report_retention(ctx, scope).await?;
                return Ok(FlushOutcome::Clean);
            }
            let handle = self.dev.local();
            self.persist_manifest(
                ctx,
                &*handle,
                Edit {
                    materialized: Some((scope, advance_to)),
                    exclude: None,
                },
            )
            .await?;
            if let Some(s) = self.st().scopes.get_mut(&scope) {
                // §6.1 item 4's rate limit: the next advance-only move
                // waits for the interval (or a lag burst).
                s.last_advance = Some(self.now());
            }
            self.report_retention(ctx, scope).await?;
            // §7.3: every batch moves the drain epoch — an advance is a
            // batch that wrote the manifest, and parked waiters re-check
            // the world against it.
            self.bump_drain();
            return Ok(FlushOutcome::Advanced {
                materialized: advance_to,
            });
        }
        if snapshot.batch.len() > self.config.dw_capacity() {
            // Unreachable while ingest keeps its dirty bound (it flushes at
            // `max_dirty_pages`, which `Config::validate` keeps within one
            // batch). Splitting a snapshot would put pages on disk that are
            // ahead of any LSN the manifest could honestly record, so this
            // refuses instead.
            let sticky = Sticky::Unsupported(
                "a flush snapshot exceeds the doublewrite capacity: the dirty bound is broken",
            );
            let e = sticky.store_error();
            self.fail_flush(scope, sticky);
            return Err(e);
        }
        let handle = self.dev.local();
        let materialized = match self
            .write_batch(ctx, &*handle, scope, snapshot.covered, &snapshot.batch)
            .await
        {
            Ok(m) => {
                if let Some(s) = self.st().scopes.get_mut(&scope) {
                    s.last_batch_pages = snapshot.batch.len();
                    s.last_batch_lsn = m;
                }
                // Batch step 10: the drain epoch moves, paused ingest
                // below the resume mark goes back to the scheduler, and
                // parked readers re-check (§7.3).
                self.bump_drain();
                m
            }
            Err(e) => {
                if let Some(sticky) = Sticky::flush(&e) {
                    self.fail_flush(scope, sticky);
                }
                // A failed batch also moves the epoch: waiters see the
                // final answer instead of hanging (§7.3, §8.3).
                self.bump_drain();
                return Err(e);
            }
        };
        self.report_retention(ctx, scope).await?;
        Ok(FlushOutcome::Flushed {
            pages: snapshot.batch.len(),
            materialized,
        })
    }

    fn fail_flush(&self, scope: ScopeId, sticky: Sticky) {
        let mut st = self.st();
        if let Some(s) = st.scopes.get_mut(&scope) {
            s.flush_failed.get_or_insert(sticky);
        }
    }

    /// Which scope the materializer serves next (§6.2): urgent scopes
    /// oldest request first; then scopes over the soft watermark, by
    /// fullness; then the remaining chained scopes by `head_since` —
    /// oldest first, ties by scope id, because LSNs cannot be compared
    /// across scopes and wall time can; then advance-only scopes that
    /// are due. `None` means park.
    pub(crate) fn pick_materialize(&self, bg: &bg::BgShared) -> Option<ScopeId> {
        // Urgent first — a paused scope never waits behind more than one
        // batch (the loop re-checks after every one). A stale request
        // (drained meanwhile, or the scope has since failed or gone) is
        // dropped and the scan proceeds.
        if let Some(scope) = bg.pop_urgent() {
            let serve = {
                let st = self.st();
                st.scopes
                    .get(&scope)
                    .is_some_and(|s| s.flush_failed.is_none())
            };
            if serve {
                return Some(scope);
            }
        }
        let st = self.st();
        let now = self.now();
        let mut soft: Vec<(f32, ScopeId)> = Vec::new();
        let mut chained: Vec<(Instant, ScopeId)> = Vec::new();
        let mut advance: Vec<(Instant, ScopeId)> = Vec::new();
        for (scope, s) in st.scopes.iter() {
            if s.flush_failed.is_some() {
                // §8.3: a failed scope is skipped from then on — nothing
                // can drain its chains, and ingesting more only grows
                // memory. Reads at or below `ingested` still work (§7.4).
                continue;
            }
            if !s.chains.is_empty() && !Self::can_fold(s) {
                // M7: a floor pins every pending record; a batch would be
                // empty. Its chains wait for the floor (or the bound).
                continue;
            }
            if !s.chains.is_empty() {
                let fullness = f32::max(
                    s.chain_records as f32 / self.config.max_chain_records as f32,
                    s.chains.len() as f32 / self.config.max_dirty_pages as f32,
                );
                if fullness >= bg.cfg.soft_fraction {
                    soft.push((fullness, *scope));
                } else {
                    chained.push((s.head_since.unwrap_or(now), *scope));
                }
            } else if s.ingested > s.materialized {
                // §6.1 item 4: page-neutral progress moves the manifest at
                // most once per interval — unless the lag burst says
                // retention is falling behind.
                let lag = s.ingested.0.saturating_sub(s.materialized.0);
                let due = s.last_advance.is_none()
                    || lag > bg.cfg.advance_lag_bytes
                    || now.duration_since(s.last_advance.unwrap()) >= bg.cfg.advance_interval;
                if due {
                    let since = s.last_advance.unwrap_or_else(|| {
                        now.checked_sub(bg.cfg.advance_interval)
                            .unwrap_or(now)
                    });
                    advance.push((since, *scope));
                }
            }
        }
        soft.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });
        if let Some((_, scope)) = soft.first() {
            return Some(*scope);
        }
        chained.sort_by_key(|(since, scope)| (*since, *scope));
        if let Some((_, scope)) = chained.first() {
            return Some(*scope);
        }
        advance.sort_by_key(|(since, scope)| (*since, *scope));
        advance.first().map(|(_, scope)| *scope)
    }

    /// How long the materializer parks when nothing is to materialize
    /// (§6.1, C8): a cadence tick while any chain exists, the earliest
    /// advance deadline while some scope lags, no timer at all otherwise.
    pub(crate) fn materialize_park(&self, cfg: &BgConfig, now: Instant) -> Option<Duration> {
        let st = self.st();
        // A flush-failed scope's chains can never drain (S19): they hold
        // no cadence — waking every interval to refuse again would burn
        // the core the tasks share for the life of the instance.
        if st
            .scopes
            .values()
            .any(|s| !s.chains.is_empty() && s.flush_failed.is_none() && Self::can_fold(s))
        {
            return Some(cfg.materialize_interval);
        }
        st.scopes
            .values()
            .filter(|s| s.ingested > s.materialized)
            .filter_map(|s| {
                let lag = s.ingested.0.saturating_sub(s.materialized.0);
                if lag > cfg.advance_lag_bytes {
                    return Some(now);
                }
                s.last_advance.map_or(Some(now), |t| Some(t + cfg.advance_interval))
            })
            .min()
            .map(|earliest| earliest.checked_duration_since(now).unwrap_or_default())
    }

    /// The lowest registered read floor of a scope, if any.
    fn lowest_floor(s: &ScopeState) -> Option<Lsn> {
        s.read_floors.values().copied().min()
    }

    /// Whether a batch for this scope can fold anything: some chain record
    /// ends at or below the lowest floor — or the scope is paused at the
    /// chain bound, which overrides floors (M7). A pinned scope is skipped
    /// by the materializer's pick, the way a flush-failed one is, so it
    /// does not take every tick from the scopes that can progress.
    fn can_fold(s: &ScopeState) -> bool {
        if s.paused {
            return true;
        }
        match Self::lowest_floor(s) {
            None => true,
            Some(f) => s
                .chains
                .values()
                .filter_map(|c| c.first())
                .any(|e| e.end <= f.min(s.ingested)),
        }
    }

    /// The scope's materialization batch (§6.3): pages with pending
    /// chains, OLDEST CHAIN FIRST, at most one doublewrite capacity of
    /// them. Each chain is COPIED and its records composed onto the
    /// page's base image (the materializer's apply — §6.3); the live
    /// chain is trimmed to the copied prefix only at publish, so ingest
    /// appending during the batch's I/O is never lost and a concurrent
    /// read composes base + the FULL chain (fresher than the batch, never
    /// staler — §6.4). `materialized_to` is the manifest value this batch
    /// earns: below every record still pending anywhere, or the ingested
    /// LSN when none are.
    async fn snapshot(&self, ctx: &OpCtx<'_>, scope: ScopeId) -> Result<Snapshot, StoreError> {
        // The chains AND the snapshot's LSNs in one lock hold (R1): the
        // header's LSN must cover exactly the records the copied chains
        // carry — an ingest landing after the copy must not be counted,
        // or a crash before the manifest would make recovery complete a
        // batch whose header covers records its images never carried.
        let (copied, materialized, ingested, covered, pending_past_cover) = {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            // R4 (§4.5 promise 5, review §17.2): a batch never folds past
            // the scope's lowest registered read floor — `set_read_floor`
            // promises versions at or above the floor stay readable, and
            // materializing past it would strand every read between the
            // floor and the fold behind `TooOld`. Records above `covered`
            // stay pending: the publish trims each page's live chain to
            // the copied PREFIX, so they survive for the next batch.
            // M7 (02-storage review), decided: the chain bound wins over a
            // floor. A scope paused at the bound folds everything it has
            // ingested — a floor that held it would leave the pause with
            // nothing to drain, and its readers waiting forever; readers
            // below the fold get `TooOld` and retry at a newer LSN.
            let floor = if s.paused { None } else { Self::lowest_floor(s) };
            let covered = floor.map_or(s.ingested, |f| f.min(s.ingested));
            let mut keys: Vec<PageKey> = s.chains.keys().copied().collect();
            keys.sort_unstable_by_key(|k| {
                (
                    s.chains
                        .get(k)
                        .and_then(|c| c.first())
                        .map(|e| e.start.0)
                        .unwrap_or(u64::MAX),
                    k.segment.0,
                    k.page_no,
                )
            });
            if keys.len() > self.config.dw_capacity() {
                // Never a silent partial batch: a header over a truncated
                // batch would claim records its images do not carry (the
                // unreachable sibling of R1's loss). Sticky, like every
                // flush failure.
                let sticky = Sticky::Unsupported(
                    "a flush snapshot exceeds the doublewrite capacity: the dirty bound is broken",
                );
                self.fail_flush(scope, sticky.clone());
                return Err(sticky.store_error());
            }
            // R4's ENFORCEMENT, not just its bookkeeping: the batch
            // composes only what it COVERS. A record past `covered`
            // (above the floor) must stay in the live chain — folding it
            // into the image while the header records `covered` would
            // make recovery complete the batch to `covered` and re-pull
            // the record onto the page that already holds it
            // (double-apply), and the manifest would advance past the
            // floor, breaking the reader's `TooOld` promise.
            //
            // `covered` must also be a RECORD BOUNDARY no pending record
            // straddles: the doublewrite header's LSN is what recovery
            // resumes ingest from (`ingested = max(ingested, through)`),
            // so a floor landing mid-record would name bytes that are
            // neither in any image nor ever re-pulled — silent loss, and
            // the next decode would fail mid-record. So `covered` stops
            // at the FIRST not-fully-covered record's start.
            //
            // Snapping only to chain records is not enough: page-neutral
            // records (commits, heartbeats) are in no chain, and a floor
            // inside one used to pass through unsnapped (H4). So `covered`
            // is the END OF A RECORD the store knows: the latest chain
            // record ending at or below the floor, or the materialized LSN
            // (a boundary) when there is none. Every chain record ending at
            // or below the floor still ends at or below `covered` — records
            // do not overlap, so none lies between — and page-neutral
            // records between `covered` and the floor are simply ingested
            // again after a crash, which changes no page.
            let raw = covered;
            let covered = if raw >= s.ingested {
                s.ingested
            } else {
                s.chains
                    .values()
                    .flatten()
                    .map(|e| e.end)
                    .filter(|end| *end <= raw)
                    .max()
                    .unwrap_or(s.materialized)
                    // Never below the materialized LSN, even under a floor
                    // registered below it (a lagging reader): that much is
                    // already on disk, and a lower `covered` would move the
                    // manifest backwards, mid-record.
                    .max(s.materialized)
            };
            let pending_past_cover = s
                .chains
                .values()
                .flatten()
                .any(|e| e.end > covered);
            let copied: Vec<(PageKey, Vec<ChainRec>)> = keys
                .into_iter()
                .filter_map(|k| {
                    s.chains.get(&k).map(|c| {
                        let prefix: Vec<ChainRec> = c
                            .iter()
                            .take_while(|e| e.end <= covered)
                            .cloned()
                            .collect();
                        (k, prefix)
                    })
                })
                .collect();
            (copied, s.materialized, s.ingested, covered, pending_past_cover)
        };
        // TEST ONLY (R1): the window this hook occupies is exactly the
        // race the same-fix ingested read closes — ingest running here is
        // covered by whatever `ingested` the snapshot reports.
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(hook) = self
            .post_copy_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook();
        }
        let mut batch = Vec::with_capacity(copied.len());
        for (key, recs) in copied {
            if recs.is_empty() {
                continue;
            }
            let mut page = self
                .page_data(ctx, scope, key)
                .await?
                .unwrap_or_else(PageData::zero);
            for e in &recs {
                self.plan
                    .apply_to_image(&mut page, &e.rec, e.start, scope, key)?;
            }
            let materialized_through = recs
                .last()
                .map(|e| e.end)
                .expect("a non-empty chain has a first record");
            batch.push(BatchEntry {
                key,
                image: page.image,
                page_lsn: page.page_lsn,
                materialized_through,
            });
        }
        Ok(Snapshot {
            materialized,
            ingested,
            covered,
            pending_past_cover,
            batch,
        })
    }

    /// One batch: doublewrite, sync, home files, sync, manifest, clear.
    /// `snapshot_ingested` — the ingested LSN the batch is a snapshot OF —
    /// is what the doublewrite header records (a completed batch is the
    /// whole snapshot, crash tests pin it); the MANIFEST value is computed
    /// after install from what actually pends (§6.3).
    async fn write_batch(
        &self,
        ctx: &OpCtx<'_>,
        handle: &dyn BlockHandle,
        scope: ScopeId,
        snapshot_ingested: Lsn,
        batch: &[BatchEntry],
    ) -> Result<Lsn, StoreError> {
        let header_len = self.config.dw_header_len();
        let seq = {
            let mut n = lock(&self.batch_seq);
            *n += 1;
            *n
        };
        let plan = DwBatch {
            scope,
            seq,
            ingested: snapshot_ingested,
            entries: batch
                .iter()
                .map(|e| DwEntry {
                    segment: e.key.segment,
                    page_no: e.key.page_no,
                    page_lsn: e.page_lsn,
                    image_crc: crc(&e.image),
                })
                .collect(),
        };
        let mut bytes = Vec::with_capacity(header_len + batch.len() * PAGE_SIZE);
        bytes.extend_from_slice(&encode_dw_header(&plan, header_len));
        for e in batch {
            bytes.extend_from_slice(&e.image);
        }
        let dw_name = FileName(DBLWRITE_NAME.into());
        // A doublewrite file created by this flush needs its directory
        // entry durable before the batch's sync can vouch for it: the
        // device's rule is that `sync_namespace` makes a create durable
        // (§4.8). The in-memory fake keeps unsynced creations, so only
        // this reasoning stands behind it.
        let created = open_file(handle, ctx, &dw_name, false).await?.is_none();
        let dw = handle.open(ctx, &dw_name, true).await.map_err(io_err)?;
        write_bytes(handle, ctx, dw, 0, &bytes).await?;
        handle.sync(ctx, dw).await.map_err(io_err)?;
        if created {
            handle.sync_namespace().await.map_err(io_err)?;
        }

        // The home gate covers the WHOLE publish — install, then the
        // chain trim and the base-cache update — in one hold (R2): the
        // gate's release is what makes the new on-disk state and the new
        // cached base visible TOGETHER. Between install and trim, slots
        // already say a page is on disk while its chain still carries the
        // batch's records: a routing cursor reading that gap paired the
        // fresh disk image with the untrimmed chain, double-counted the
        // fold, and mis-routed the record onto the next page.
        let _home = self.home_gate.lock().await;
        self.install_locked(ctx, handle, scope, batch, false).await?;
        // TEST ONLY (R2): after the install, still INSIDE the gate hold
        // and BEFORE the trim — the publish is exactly halfway. A route
        // run while this hook is in flight must wait on this gate to see
        // the post-publish state; that wait is what the R2 regression
        // test holds open from another thread. On the pre-fix order the
        // same hook position sat outside the hold, and the halfway state
        // (slots advanced, chain untrimmed) was live for any reader.
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(hook) = self
            .post_install_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook();
        }
        {
            let mut st = self.st();
            let s = Self::scope_mut(&mut st, scope)?;
            for e in batch {
                // The copied prefix of this page's chain is on disk: trim
                // the live chain to entries appended during the batch's
                // I/O (their LSNs are past the prefix's last start). What
                // remains pending bounds the manifest honestly.
                if let Some(chain) = s.chains.get_mut(&e.key) {
                    // Keep only entries the composed image does not carry:
                    // records appended during the batch's I/O (their LSNs
                    // at or past the prefix's materialized end).
                    chain.retain(|c| c.start >= e.materialized_through);
                }
                // An emptied chain stops being dirty state: drop the husk.
                if s.chains.get(&e.key).is_some_and(|c| c.is_empty()) {
                    s.chains.remove(&e.key);
                }
                s.dirty_count = s.chains.len();
                s.chain_records = s.chains.values().map(|c| c.len()).sum();
                if s.dirty_count == 0 {
                    // The chains drained: the next chain's first record
                    // re-stamps `head_since`. The materializer's
                    // oldest-first ordering is about THIS generation of
                    // chains, not the scope's first ever — a frozen stamp
                    // would rank a scope's brand-new chains oldest
                    // forever.
                    s.head_since = None;
                }
                // The disk now holds the composed image: cache it CLEAN.
                // A page re-chained during the batch has its base here and
                // its fresh records in the chain — the current state.
                match s.pages.get_mut(&e.key) {
                    Some(entry) => {
                        entry.image = e.image.clone();
                        entry.page_lsn = e.page_lsn;
                    }
                    None => {
                        s.pages.insert(
                            e.key,
                            PageEntry {
                                image: e.image.clone(),
                                page_lsn: e.page_lsn,
                            },
                        );
                        s.order.push_back(e.key);
                    }
                }
            }
            // Pages became clean here; the cache bound applies to them at
            // once, not at the next append.
            evict(s, self.config.cache_pages, None);
        }
        // The publish is complete — on-disk state and cached base are
        // visible together, and the gate's job is done. Release it before
        // the manifest and doublewrite-clear I/O: a concurrent route or
        // read waiting on the gate must not also wait for this flush's
        // bookkeeping (R2's fix holds the gate only across the publish).
        drop(_home);
        // §6.3: materialized_lsn is the lowest LSN that still has an
        // unwritten record in any chain — the minimum of what this batch
        // materialized through, and the ingested LSN when nothing pends.
        let materialized = {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            // The LIVE ingested LSN — records ingested while this batch's
            // I/O ran are materialized too if nothing pends past them.
            let ingested = s.ingested;
            let pending_min = s.chains.values().flatten().map(|c| c.start).min();
            pending_min.map_or(ingested, |m| m.min(ingested))
        };

        self.persist_manifest(
            ctx,
            handle,
            Edit {
                materialized: Some((scope, materialized)),
                exclude: None,
            },
        )
        .await?;
        self.clear_doublewrite(ctx, handle).await?;
        Ok(materialized)
    }

    /// Writes a batch's pages to their home files: each image, and its
    /// record. Returns the number of pages written. The caller must not
    /// hold the home gate; this takes it.
    ///
    /// With `repair`, a page whose home copy already holds exactly this
    /// image is skipped — recovery's path, where most of a batch has
    /// usually landed. Any read error counts as "not current": the page is
    /// rewritten, and if that fails the failure is the real one.
    /// Install with the home gate taken here — recovery's shape.
    async fn install(
        &self,
        ctx: &OpCtx<'_>,
        handle: &dyn BlockHandle,
        scope: ScopeId,
        batch: &[BatchEntry],
        repair: bool,
    ) -> Result<usize, StoreError> {
        let _home = self.home_gate.lock().await;
        self.install_locked(ctx, handle, scope, batch, repair).await
    }

    /// The install body, for a caller that ALREADY holds the home gate
    /// (write_batch's publish: the trim and the base-cache update must
    /// land inside the same gate hold — R2).
    async fn install_locked(
        &self,
        ctx: &OpCtx<'_>,
        handle: &dyn BlockHandle,
        scope: ScopeId,
        batch: &[BatchEntry],
        repair: bool,
    ) -> Result<usize, StoreError> {
        let mut files: HashMap<FileName, FileId> = HashMap::new();
        let mut records: RecordWrites = HashMap::new();
        let mut present: HashMap<SegmentId, u32> = HashMap::new();
        let mut written = 0usize;
        for e in batch {
            if repair && home_is_current(handle, ctx, scope, e).await {
                continue;
            }
            let f = open_cached(
                handle,
                ctx,
                &mut files,
                page_file(scope, e.key.segment),
                true,
            )
            .await?;
            write_bytes(
                handle,
                ctx,
                f,
                e.key.page_no as u64 * PAGE_SIZE as u64,
                &e.image,
            )
            .await?;
            let record = encode_page_record(&PageRecord::seal(&e.image, e.page_lsn));
            let block = e.key.page_no as usize / PAGE_RECS_PER_BLOCK;
            records
                .entry((e.key.segment, block))
                .or_default()
                .push((e.key.page_no as usize % PAGE_RECS_PER_BLOCK, record));
            let count = present.entry(e.key.segment).or_insert(0);
            *count = (*count).max(e.key.page_no.saturating_add(1));
            written += 1;
        }
        for ((segment, block), list) in records {
            let f = open_cached(handle, ctx, &mut files, meta_file(scope, segment), true).await?;
            // A record is 64 bytes inside a shared block: read the block,
            // patch this batch's records into it, write it back. Flushes
            // are serialized and lazy reads take the home gate, so no other
            // writer or reader meets this read-modify-write.
            let off = block as u64 * BLOCK as u64;
            let mut blk = AlignedBuf::zeroed(BLOCK);
            if handle.len(f).await.map_err(io_err)? > off {
                blk = handle.read_at(ctx, f, off, blk).await.map_err(io_err)?;
            }
            for (slot, record) in list {
                blk.as_mut_slice()[slot * PAGE_REC_LEN..(slot + 1) * PAGE_REC_LEN]
                    .copy_from_slice(&record);
            }
            handle.write_at(ctx, f, off, blk).await.map_err(io_err)?;
        }
        for f in files.values() {
            handle.sync(ctx, *f).await.map_err(io_err)?;
        }
        // A file created by this batch needs its directory entry durable
        // too (the device's crash rule, §4.8).
        handle.sync_namespace().await.map_err(io_err)?;
        {
            let mut st = self.st();
            let s = Self::scope_mut(&mut st, scope)?;
            for (segment, count) in present {
                let slots = s.slots.entry(segment).or_insert(0);
                *slots = (*slots).max(count);
            }
        }
        Ok(written)
    }

    async fn persist_manifest(
        &self,
        ctx: &OpCtx<'_>,
        handle: &dyn BlockHandle,
        edit: Edit,
    ) -> Result<(), StoreError> {
        let block = {
            let st = self.st();
            let mut scopes: Vec<layout::ManifestScope> = st
                .scopes
                .iter()
                .filter(|(scope, _)| Some(**scope) != edit.exclude)
                .map(|(scope, s)| layout::ManifestScope {
                    scope: *scope,
                    key_id: s.key.key_id,
                    materialized: match edit.materialized {
                        Some((target, lsn)) if target == *scope => lsn,
                        _ => s.materialized,
                    },
                    segments: {
                        let mut v: Vec<SegmentId> = s.slots.keys().copied().collect();
                        v.sort_unstable();
                        v
                    },
                })
                .collect();
            scopes.sort_unstable_by_key(|s| s.scope);
            let manifest = layout::Manifest {
                instance: self.instance,
                scopes,
            };
            encode_manifest(&manifest).map_err(|e| match e {
                LayoutError::TooLarge => StoreError::Unsupported(
                    "the page store manifest is full: one 4 KiB block of scopes and segments",
                ),
                LayoutError::Corrupt | LayoutError::UnknownVersion(_) => manifest_damage(),
            })?
        };
        // Write, sync, rename, sync namespace: the manifest is either the
        // old one or the new one, never a mix (§4.8).
        let tmp = FileName(MANIFEST_TMP_NAME.into());
        // A leftover temp file may be one whose sync failed (S19 poisons
        // it for good): start from a fresh file so one failed manifest
        // sync does not wedge every later one.
        let _ = handle.remove(ctx, &tmp).await;
        let f = handle.open(ctx, &tmp, true).await.map_err(io_err)?;
        write_bytes(handle, ctx, f, 0, &block).await?;
        handle.sync(ctx, f).await.map_err(io_err)?;
        handle
            .rename(ctx, &tmp, &FileName(MANIFEST_NAME.into()))
            .await
            .map_err(io_err)?;
        handle.sync_namespace().await.map_err(io_err)?;
        // Durable: now it is true in memory too.
        let mut st = self.st();
        if let Some(scope) = edit.exclude {
            st.scopes.remove(&scope);
        }
        if let Some((scope, lsn)) = edit.materialized {
            if let Some(s) = st.scopes.get_mut(&scope) {
                s.materialized = lsn;
            }
        }
        Ok(())
    }

    async fn clear_doublewrite(&self, ctx: &OpCtx<'_>, handle: &dyn BlockHandle) -> Result<(), StoreError> {
        let header_len = self.config.dw_header_len();
        let dw = handle
            .open(ctx, &FileName(DBLWRITE_NAME.into()), true)
            .await
            .map_err(io_err)?;
        write_bytes(handle, ctx, dw, 0, &vec![0u8; header_len]).await?;
        handle.sync(ctx, dw).await.map_err(io_err)
    }

    /// Reports the materialized LSN as this instance's retention value —
    /// only after the manifest that records it is durable (§4.4 promise 5).
    async fn report_retention(&self, ctx: &OpCtx<'_>, scope: ScopeId) -> Result<(), StoreError> {
        if !self.config.report_retention {
            return Ok(());
        }
        let reported = {
            let st = self.st();
            let s = Self::scope(&st, scope)?;
            (s.materialized, s.retention_reported)
        };
        if reported.1 == Some(reported.0) {
            return Ok(());
        }
        self.log
            .set_retained_from(
                ctx,
                scope,
                RetentionHolder::PageStore {
                    instance: self.instance,
                },
                reported.0,
            )
            .await?;
        let mut st = self.st();
        if let Some(s) = st.scopes.get_mut(&scope) {
            s.retention_reported = Some(reported.0);
        }
        Ok(())
    }

    // -- scope administration ----------------------------------------------

    async fn attach_scope(
        &self,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
        lineage: Option<Lineage>,
        key: KeyRef,
    ) -> Result<(), StoreError> {
        if lineage.is_some() {
            // §4.6: the branch hook exists; v1 does not implement it.
            return Err(StoreError::Unsupported("branch lineage attach"));
        }
        let gate = self.ingest_gate(scope);
        let _ingesting = gate.lock().await;
        let _flushing = self.flush_gate.lock().await;
        if self.st().scopes.contains_key(&scope) {
            return Err(StoreError::ScopeExists(scope));
        }
        let handle = self.dev.local();
        // S18: a scope id is never reused, so any page file still carrying
        // it is a leftover (a detach interrupted before its manifest
        // write) and can never be anyone's pages.
        self.remove_scope_files(&*handle, ctx, scope).await?;
        {
            let mut st = self.st();
            st.scopes.insert(scope, ScopeState::fresh(key, Lsn(0)));
        }
        if let Err(e) = self.persist_manifest(ctx, &*handle, Edit::default()).await {
            // Not attached after all: the scope and its gate are both
            // forgotten, so a retry starts clean.
            self.st().scopes.remove(&scope);
            lock(&self.ingest_gates).remove(&scope);
            return Err(e);
        }
        // §4.3: the generation moves after the manifest write succeeds —
        // the scheduler's next reconcile subscribes the new scope.
        self.note_scope_set_changed();
        Ok(())
    }

    /// Stops materializing the scope, releases its log retention if it
    /// reported one, and deletes its page files. Scope ids are never
    /// reused (S18), so nothing can read those pages again.
    ///
    /// The order is what a crash between any two steps needs: the holder
    /// goes first (a holder left behind would pin the log forever), the
    /// manifest next (a scope the manifest no longer lists is an orphan
    /// whose files `open` sweeps), the files last.
    async fn detach_scope(&self, ctx: &OpCtx<'_>, scope: ScopeId) -> Result<(), StoreError> {
        let gate = self.ingest_gate(scope);
        let _ingesting = gate.lock().await;
        let _flushing = self.flush_gate.lock().await;
        let _home = self.home_gate.lock().await;
        let reported = Self::scope(&self.st(), scope)?.retention_reported;
        if self.config.report_retention && reported.is_some() {
            let holder = RetentionHolder::PageStore {
                instance: self.instance,
            };
            match self.log.release_holder(ctx, scope, holder).await {
                Ok(()) => {}
                // The log scope is already gone: there is no holder left
                // to release. Anything else is a real refusal.
                Err(StoreError::UnknownScope(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let handle = self.dev.local();
        self.persist_manifest(
            ctx,
            &*handle,
            Edit {
                materialized: None,
                exclude: Some(scope),
            },
        )
        .await?;
        // The scope is gone from the manifest whatever the device does
        // next, so its gate goes with it now: a failed file removal must
        // not leave the entry behind. The files are removed last — `open`
        // sweeps them as orphans if that fails.
        lock(&self.ingest_gates).remove(&scope);
        self.remove_scope_files(&*handle, ctx, scope).await?;
        self.note_scope_set_changed();
        Ok(())
    }

    /// The scope set moved (attach or detach, after its manifest write —
    /// §4.3): bump the generation and wake the scheduler's reconcile. A
    /// detach also wakes the drain waiters: a paused reader of the gone
    /// scope wakes to `UnknownScope` instead of waiting on a drain that
    /// will never come.
    fn note_scope_set_changed(&self) {
        {
            let mut st = self.st();
            st.scopes_gen += 1;
        }
        let Some(bg) = self.bg() else { return };
        bg.gen_bumps.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        bg.wake_sched();
        let waiters = std::mem::take(&mut *lock(&bg.drain_waiters));
        for (_, w) in waiters {
            w.wake();
        }
    }

    async fn remove_scope_files(
        &self,
        handle: &dyn BlockHandle,
        ctx: &OpCtx<'_>,
        scope: ScopeId,
    ) -> Result<usize, StoreError> {
        let names = handle.list().await.map_err(io_err)?;
        let mut removed = 0usize;
        for name in names {
            let mine = parse_meta_file(&name.0)
                .or_else(|| parse_page_file(&name.0))
                .is_some_and(|(owner, _)| owner == scope);
            if mine {
                handle.remove(ctx, &name).await.map_err(io_err)?;
                removed += 1;
            }
        }
        if removed > 0 {
            handle.sync_namespace().await.map_err(io_err)?;
        }
        Ok(removed)
    }

    // -- recovery -----------------------------------------------------------

    /// Lists the page files and measures them: for each segment of an
    /// attached scope, how many page records its record file holds. The
    /// count is in whole 4 KiB blocks — a page past the last record in the
    /// final block reads as never written, which is the right answer — and
    /// it is what later lets a read decide whether a page can be on disk.
    async fn measure(
        &self,
        handle: &dyn BlockHandle,
        ctx: &OpCtx<'_>,
    ) -> Result<Measured, StoreError> {
        let data_files = page_files(&handle.list().await.map_err(io_err)?);
        let mut present: HashMap<(ScopeId, SegmentId), (bool, bool)> = HashMap::new();
        for (scope, segment, is_meta) in &data_files {
            if self.st().scopes.contains_key(scope) {
                let both = present.entry((*scope, *segment)).or_insert((false, false));
                if *is_meta {
                    both.1 = true;
                } else {
                    both.0 = true;
                }
            }
        }
        let mut lengths = Vec::new();
        for (scope, segment) in present.keys() {
            let Some(f) = open_file(handle, ctx, &meta_file(*scope, *segment), false).await?
            else {
                continue;
            };
            let len = handle.len(f).await.map_err(io_err)?;
            if len % PAGE_REC_LEN as u64 != 0 {
                return Err(page_damage(
                    *scope,
                    PageKey {
                        segment: *segment,
                        page_no: 0,
                    },
                ));
            }
            let count = u32::try_from(len / PAGE_REC_LEN as u64).unwrap_or(u32::MAX);
            lengths.push((*scope, *segment, count));
        }
        let mut st = self.st();
        for (scope, segment, count) in lengths {
            let slots = Self::scope_mut(&mut st, scope)?
                .slots
                .entry(segment)
                .or_insert(0);
            *slots = (*slots).max(count);
        }
        Ok(Measured {
            data_files,
            present,
        })
    }

    async fn recover(&mut self, ctx: &OpCtx<'_>) -> Result<(), StoreError> {
        let handle = self.dev.local();
        let data_files = page_files(&handle.list().await.map_err(io_err)?);

        // 1. The restart point.
        let manifest = match read_manifest(&*handle, ctx).await? {
            Some(m) => m,
            // Pages with no manifest: the LSN they are a replay through is
            // unknown, and ingesting from 0 onto them would route every
            // insert by an open page that already holds it.
            None if !data_files.is_empty() => return Err(manifest_damage()),
            None => layout::Manifest {
                instance: self.config.instance.unwrap_or(1),
                scopes: Vec::new(),
            },
        };
        self.instance = manifest.instance;
        {
            let mut st = self.st();
            for s in &manifest.scopes {
                let mut state = ScopeState::fresh(KeyRef { key_id: s.key_id }, s.materialized);
                for segment in &s.segments {
                    // Known to exist; its record count is measured below.
                    state.slots.insert(*segment, 0);
                }
                st.scopes.insert(s.scope, state);
            }
        }

        // What the durable manifest lists. A segment with pages on disk
        // that it does not name is not covered by any materialized LSN.
        let listed: HashSet<(ScopeId, SegmentId)> = {
            let st = self.st();
            st.scopes
                .iter()
                .flat_map(|(scope, s)| s.slots.keys().map(move |segment| (*scope, *segment)))
                .collect()
        };
        let mut rewrote_manifest = false;

        // 2. Finish an interrupted batch, before anything is served.
        let mut repaired = 0usize;
        let mut completed = false;
        if let Some((scope, through, batch)) = read_dw_batch(&*handle, ctx).await? {
            let attached = self.st().scopes.contains_key(&scope);
            let materialized = Self::scope(&self.st(), scope)
                .map(|s| s.materialized)
                .unwrap_or(Lsn(0));
            // A batch older than the manifest is not one this restart can
            // learn anything from; it is simply overwritten by the next.
            if attached && through >= materialized {
                repaired = self.install(ctx, &*handle, scope, &batch, true).await?;
                // The manifest names segments from the store's bookkeeping,
                // and `install` recorded only the segments of the pages it
                // rewrote. The files are measured first: a segment whose
                // batch pages all survived the crash would otherwise be
                // left out of the manifest it has to appear in.
                self.measure(&*handle, ctx).await?;
                if through > materialized {
                    self.persist_manifest(
                        ctx,
                        &*handle,
                        Edit {
                            materialized: Some((scope, through)),
                            exclude: None,
                        },
                    )
                    .await?;
                    rewrote_manifest = true;
                }
                // The scope's pages are now, in their home files, the
                // replay of the log below `through` — so ingest resumes
                // exactly there. Both counters move: the manifest only
                // names a point, and a scope whose `ingested` stayed at 0
                // would replay the whole log onto pages that already hold
                // it, routing each record by an open page that has moved
                // past it.
                {
                    let mut st = self.st();
                    let s = Self::scope_mut(&mut st, scope)?;
                    s.materialized = s.materialized.max(through);
                    s.ingested = s.ingested.max(through);
                }
                self.clear_doublewrite(ctx, &*handle).await?;
                completed = true;
            }
        }

        // 3. Every attached scope's files, measured and checked against the
        // manifest. Listed again: completing a batch may have created
        // segment files.
        let Measured {
            data_files,
            present: files_of,
        } = self.measure(&*handle, ctx).await?;
        {
            // A listed segment without both of its files has lost pages the
            // log may no longer rebuild — serving zeros for them would be
            // silent data loss.
            for (scope, segment) in &listed {
                if files_of.get(&(*scope, *segment)) != Some(&(true, true)) {
                    return Err(page_damage(
                        *scope,
                        PageKey {
                            segment: *segment,
                            page_no: 0,
                        },
                    ));
                }
            }
            // A file the manifest does not list is not covered by any
            // materialized LSN. Once step 2 has rewritten the manifest
            // from the files on disk, everything on disk is listed.
            if !rewrote_manifest {
                for (scope, segment) in files_of.keys() {
                    if !listed.contains(&(*scope, *segment)) {
                        return Err(manifest_damage());
                    }
                }
            }
        }

        // 5. Each segment's open page must read back. It is the page every
        // later insert is routed by; one read per segment is cheap insurance
        // that its image and record agree.
        let mut open_pages: Vec<(ScopeId, SegmentId, u32)> = Vec::new();
        {
            let st = self.st();
            for (scope, state) in st.scopes.iter() {
                for (segment, slots) in state.slots.iter() {
                    if *slots > 0 {
                        open_pages.push((*scope, *segment, *slots));
                    }
                }
            }
        }
        for (scope, segment, slots) in open_pages {
            let high = scan_high(&*handle, ctx, scope, segment, slots)
                .await?
                .ok_or_else(|| page_damage(scope, PageKey { segment, page_no: 0 }))?;
            let key = PageKey {
                segment,
                page_no: high,
            };
            if read_page(&*handle, ctx, scope, key).await?.is_none() {
                return Err(page_damage(scope, key));
            }
            Self::scope_mut(&mut self.st(), scope)?
                .high
                .insert(segment, high);
        }

        // 6. Orphans: page files of scopes the manifest no longer lists —
        // a detach interrupted between its manifest write and its file
        // removal. Scope ids are never reused (S18), so they are nobody's.
        let mut removed = 0usize;
        // The guard is dropped before any device call: the state lock is
        // never held across an `await`, even here where nothing else runs.
        let orphans: HashSet<ScopeId> = {
            let st = self.st();
            data_files
                .iter()
                .filter(|(scope, _, _)| !st.scopes.contains_key(scope))
                .map(|(scope, _, _)| *scope)
                .collect()
        };
        for scope in orphans {
            removed += self.remove_scope_files(&*handle, ctx, scope).await?;
        }

        self.open_report = OpenReport {
            completed_batch: completed,
            repaired_pages: repaired,
            removed_orphan_files: removed,
        };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The store as a plan's page set
// ---------------------------------------------------------------------------

/// The store's page set for one scope, for one record's apply. It exists
/// only inside [`PageStore::ingest`], under the scope's ingest gate.
struct Pages<'a, D: BlockDevice, P: RedoPlan> {
    store: &'a PageStore<D, P>,
    scope: ScopeId,
}

impl<D: BlockDevice, P: RedoPlan> PageSet for Pages<'_, D, P> {
    fn scope(&self) -> ScopeId {
        self.scope
    }

    fn routing_cursor<'a>(
        &'a self,
        segment: SegmentId,
    ) -> LocalBoxFuture<'a, Result<crate::redo::RoutingCursor, StoreError>> {
        Box::pin(async move {
        // The base and its pending chain in ONE lock hold, retried until
        // CONSISTENT (every chain record at or after the base's stamp): a
        // flush's publish folds the chain prefix into the base atomically,
        // and a read that straddled it would double-count or under-count
        // the fold — both mis-routes. The base comes from the cache or,
        // on a miss, from disk: a MATERIALIZED page evicted from the
        // cache still counts its on-disk fill (a None here would read the
        // page as fresh and pile records onto a half-full image — the
        // materializer would then disagree with the cursor, loudly).
        loop {
            let (key, base, pending, first_start, may_be_on_disk) = {
                let st = self.store.st();
                let Some(s) = st.scopes.get(&self.scope) else {
                    return Ok((None, None, Vec::new()));
                };
                let Some(high) = s.high.get(&segment).copied() else {
                    return Ok((None, None, Vec::new()));
                };
                let key = PageKey {
                    segment,
                    page_no: high,
                };
                let base = s.pages.get(&key).map(|e| PageData {
                    image: e.image.clone(),
                    page_lsn: e.page_lsn,
                });
                let (pending, first_start) = s
                    .chains
                    .get(&key)
                    .map(|chain| {
                        (
                            chain.iter().map(|e| e.fill_len).collect::<Vec<usize>>(),
                            chain.first().map(|e| e.start),
                        )
                    })
                    .unwrap_or_default();
                let may_be_on_disk = s.slots.get(&segment).copied().unwrap_or(0) > key.page_no;
                (key, base, pending, first_start, may_be_on_disk)
            };
            // The consistency law (the same one `get_page` serves under):
            // every pending record lies at or after the base's stamp. A
            // publish folds the prefix into the base atomically — a read
            // that straddled it (base advanced, chain still carrying the
            // folded entries) would DOUBLE-COUNT their fill and mis-route
            // onto the next page. Yield and retry: the publish is finite.
            let consistent = match (&base, first_start) {
                (Some(b), Some(first)) => b.page_lsn <= first,
                _ => true,
            };
            if consistent {
                match base {
                    Some(b) => return Ok((Some(key.page_no), Some(b), pending)),
                    None if !may_be_on_disk => {
                        // Never written: the zero page, and the pending
                        // fold carries everything — consistent by
                        // construction.
                        return Ok((Some(key.page_no), None, pending));
                    }
                    // Materialized but evicted: load it (home-gated; the
                    // load caches it), then re-read base + chain in one
                    // hold. A load that comes back None is a FINAL answer
                    // — the disk genuinely holds no record for this page
                    // (a torn record block after a crash reads as
                    // unwritten slots) — zeros plus the pending fold is
                    // the page's true state.
                    None => {
                        let span = cascade_telemetry::Span::noop();
                        let ctx = OpCtx::new(
                            TenantContext::for_database(DatabaseId(0)),
                            &span,
                        );
                        if self
                            .store
                            .load_from_disk(&ctx, self.scope, key)
                            .await?
                            .is_none()
                        {
                            return Ok((Some(key.page_no), None, pending));
                        }
                    }
                }
            }
            YieldNow {
                yielded: false,
            }
            .await;
        }
        })
    }
}

/// One cooperative yield for a retry loop whose conflicting writer runs
/// on another task (glommio's waker re-queues the task; `futures-lite`
/// would be a new dependency for one future).
struct YieldNow {
    yielded: bool,
}

impl std::future::Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        if self.yielded {
            return std::task::Poll::Ready(());
        }
        self.yielded = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

// ---------------------------------------------------------------------------
// The contracts
// ---------------------------------------------------------------------------

/// Wakes the background tasks so they notice the store is gone (§8.2):
/// an idle task has no timer (C8), so without this a parked scheduler
/// would keep its subscriptions — and through them the log store —
/// alive forever. A task that wakes sees `shutdown` (or fails to
/// upgrade) and drops its state.
impl<D: BlockDevice, P: RedoPlan> Drop for PageStore<D, P> {
    fn drop(&mut self) {
        if let Some(bg) = self.bg.get() {
            bg.shutdown.store(true, std::sync::atomic::Ordering::Release);
            bg.wake_sched();
            bg.wake_mat();
            // Parked drain waiters (paused readers) wake to a final
            // answer instead of waiting on a store that no longer drains.
            let mut ws = lock(&bg.drain_waiters);
            for (_, w) in ws.drain(..) {
                w.wake();
            }
        }
    }
}

impl<D: BlockDevice, P: RedoPlan> PageSource for PageStore<D, P> {
    fn get_page<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        page: PageKey,
        at_lsn: Lsn,
    ) -> LocalBoxFuture<'a, Result<PageImage, StoreError>> {
        Box::pin(self.get_page_inner(ctx, scope, page, at_lsn))
    }

    fn materialized_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        Self::scope(&self.st(), scope).map(|s| s.materialized)
    }

    /// The **ingested** LSN, which is at or ahead of the materialized one:
    /// the newest version of every page is in memory up to it, so any
    /// request at or above it succeeds (§4.5 promise 5). Naming the
    /// materialized LSN instead would promise too little between flushes —
    /// a page changed since the last flush is held only in memory.
    fn oldest_readable_lsn(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
        Self::scope(&self.st(), scope).map(|s| s.ingested)
    }

    fn set_read_floor<'a>(
        &'a self,
        _ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        reader: ReaderId,
        lsn: Lsn,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            // R4: a batch never folds past the lowest floor (unless the
            // scope is paused at the chain bound — M7). A reader's floor
            // only moves forward: a floor that moved back below what was
            // already folded would promise reads the store answers with
            // `TooOld`.
            let changed = {
                let mut st = self.st();
                let floors = &mut Self::scope_mut(&mut st, scope)?.read_floors;
                let f = floors.entry(reader).or_insert(lsn);
                let moved = lsn > *f;
                *f = (*f).max(lsn);
                moved
            };
            // A raised floor may unpin chains the materializer skipped.
            if changed {
                if let Some(bg) = self.bg() {
                    bg.wake_mat();
                }
            }
            Ok(())
        })
    }
}

impl<D: BlockDevice, P: RedoPlan> PageScopes for PageStore<D, P> {
    fn attach<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
        lineage: Option<Lineage>,
        key: KeyRef,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(self.attach_scope(ctx, scope, lineage, key))
    }

    fn detach<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        scope: ScopeId,
    ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
        Box::pin(self.detach_scope(ctx, scope))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_page::{encode_cell, PageView};
    use cascade_storage_api::fake::{MemBlockDevice, MemLogStore};
    use cascade_storage_api::log_sink::LogSink;
    use cascade_storage_api::log_source::LogSubscription;
    use cascade_storage_api::scope_admin::LogScopes;
    use cascade_storage_api::types::AppendMeta;
    use cascade_types::{Epoch, Hlc, TxnId, VersionWord};
    use cascade_wal_format::{
        encode, encode_with_flags, walk, WalRecord, V2_FORMAT_VERSION, FLAG_GROUP_END,
    };
    use futures_lite::future::block_on;
    use static_assertions::assert_impl_all;

    type Store = PageStore<MemBlockDevice, HeapInsertRedo>;

    const SCOPE: ScopeId = ScopeId(7);
    const OTHER: ScopeId = ScopeId(8);
    const KEY: KeyRef = KeyRef { key_id: 1 };
    const SEGMENT: SegmentId = SegmentId(1);

    /// Encoded lengths of the two records every group below is made of.
    const INS: u64 = 36 + 4 + (26 + 3000) + 4;

    fn page(page_no: u32) -> PageKey {
        PageKey {
            segment: SEGMENT,
            page_no,
        }
    }

    fn with_ctx<R>(f: impl FnOnce(&OpCtx<'_>) -> R) -> R {
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);
        f(&ctx)
    }

    fn boot(dev: Arc<MemBlockDevice>, log: Arc<MemLogStore>, config: Config) -> Arc<Store> {
        let source: Arc<dyn LogSource> = log.clone();
        with_ctx(|ctx| {
            block_on(async {
                let store = PageStore::open(dev, source, HeapInsertRedo::new(), config)
                    .await
                    .expect("opens");
                store
                    .attach(ctx, SCOPE, None, KEY)
                    .await
                    .expect("attaches");
                store
            })
        })
    }

    struct Rig {
        dev: Arc<MemBlockDevice>,
        log: Arc<MemLogStore>,
        store: Arc<Store>,
    }

    fn rig(config: Config) -> Rig {
        let dev = Arc::new(MemBlockDevice::new());
        let log = Arc::new(MemLogStore::new());
        let store = boot(dev.clone(), log.clone(), config);
        with_ctx(|ctx| {
            block_on(async {
                log.create_scope(ctx, SCOPE, Epoch(1), KEY)
                    .await
                    .expect("log scope");
                log.open_writer(ctx, SCOPE, Epoch(1)).await.expect("opens writer");
            })
        });
        Rig { dev, log, store }
    }

    fn cell_for(xid: u64, payload: &[u8]) -> Vec<u8> {
        encode_cell(VersionWord::uncommitted(TxnId(xid)), payload).expect("a test cell fits")
    }

    /// Appends one mini-transaction at `at` — a heap insert per cell, then
    /// a commit carrying the group-end flag — and returns its end LSN.
    fn group_of(log: &MemLogStore, at: u64, xid: u64, cells: &[Vec<u8>], wait: bool) -> Lsn {
        let mut records: Vec<WalRecord> = cells
            .iter()
            .map(|cell| WalRecord::HeapInsert {
                xid,
                segment: SEGMENT,
                cell: cell.clone(),
            })
            .collect();
        records.push(WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(at),
        });
        let mut bytes = Vec::new();
        let mut off = at;
        for (i, rec) in records.iter().enumerate() {
            let encoded = if i + 1 == records.len() {
                encode_with_flags(rec, Lsn(off), 1, FLAG_GROUP_END)
            } else {
                encode(rec, Lsn(off), 1)
            };
            off += encoded.len() as u64;
            bytes.extend(encoded);
        }
        let meta = AppendMeta {
            max_commit_ts: None,
            writer_durable: Lsn(0),
        };
        with_ctx(|ctx| {
            block_on(async {
                log.append(ctx, SCOPE, Epoch(1), Lsn(at), &bytes, meta)
                    .await
                    .expect("appends");
                if wait {
                    log.wait_durable(ctx, SCOPE, Lsn(off)).await.expect("flushes")
                } else {
                    Lsn(off)
                }
            })
        })
    }

    fn group(log: &MemLogStore, at: u64, xid: u64, payloads: &[&[u8]]) -> Lsn {
        let cells: Vec<Vec<u8>> = payloads.iter().map(|p| cell_for(xid, p)).collect();
        group_of(log, at, xid, &cells, true)
    }

    fn get(store: &Store, scope: ScopeId, key: PageKey, at: Lsn) -> Result<PageImage, StoreError> {
        with_ctx(|ctx| block_on(store.get_page(ctx, scope, key, at)))
    }

    fn flush(store: &Store, scope: ScopeId) -> Result<FlushOutcome, StoreError> {
        with_ctx(|ctx| block_on(store.flush(ctx, scope)))
    }

    fn reopen(dev: Arc<MemBlockDevice>, log: Arc<MemLogStore>, config: Config) -> Result<Arc<Store>, StoreError> {
        let source: Arc<dyn LogSource> = log.clone();
        with_ctx(|_ctx| {
            block_on(PageStore::open(
                dev,
                source,
                HeapInsertRedo::new(),
                config,
            ))
        })
    }

    fn names(dev: &MemBlockDevice) -> Vec<String> {
        let listed = block_on(dev.local().list()).expect("lists");
        let mut names: Vec<String> = listed.into_iter().map(|n| n.0).collect();
        names.sort();
        names
    }

    /// §4.5 promise 1 at its edge: a request inside a record is refused
    /// before any of that record is applied, and the scope is left on the
    /// record's start.
    #[test]
    fn an_lsn_inside_a_record_is_refused_as_not_a_record_boundary() {
        let r = rig(Config::default());
        let end = group(&r.log, 0, 1, &[b"row"]);
        assert!(matches!(
            get(&r.store, SCOPE, page(0), Lsn(5)),
            Err(StoreError::NotRecordBoundary { at: Lsn(5) })
        ));
        assert_eq!(
            r.store.stats(SCOPE).unwrap().ingested,
            Lsn(0),
            "nothing of the record was applied"
        );
        let img = get(&r.store, SCOPE, page(0), end).expect("a boundary reads");
        assert_eq!(
            img.page_lsn.0,
            36 + 4 + (26 + 3) + 4,
            "the insert's end: the commit that closes the group touches no page"
        );
    }

    /// A read may ask for an LSN *below* the durable one, and the log
    /// source then serves whole records past it. The record that begins
    /// exactly at the requested LSN ends past it too, and must not be
    /// mistaken for one the request falls inside: everything below the
    /// requested LSN is applied, and the scope stops exactly there.
    /// (Found by the threaded test; this is its deterministic form.)
    #[test]
    fn a_read_below_the_durable_lsn_stops_exactly_where_asked() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"first"]);
        let end2 = group(&r.log, end1.0, 2, &[b"second"]);
        let end3 = group(&r.log, end2.0, 3, &[b"third"]);
        assert!(
            matches!(r.log.durable_lsn(SCOPE), Ok(d) if d == end3),
            "all three are durable"
        );

        // Asked for the first boundary while two more groups are durable:
        // the chunk spans all three.
        let as_of_1 = get(&r.store, SCOPE, page(0), end1).expect("a boundary is a boundary");
        assert_eq!(
            as_of_1.page_lsn.0,
            36 + 4 + (26 + 5) + 4,
            "the first row only"
        );
        assert_eq!(
            r.store.stats(SCOPE).unwrap().ingested,
            end1,
            "ingest stopped where asked"
        );

        // Then the next one, from a scope already partly ingested.
        let as_of_2 = get(&r.store, SCOPE, page(0), end2).expect("the second boundary");
        assert_eq!(as_of_2.page_lsn.0, end1.0 + 36 + 4 + (26 + 6) + 4, "two rows");
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end2);

        // An LSN that really is inside a record, below the durable LSN, is
        // still refused — and leaves the scope on the boundary before it.
        let inside = Lsn(end2.0 + 10);
        assert!(matches!(
            get(&r.store, SCOPE, page(0), inside),
            Err(StoreError::NotRecordBoundary { at }) if at == inside
        ));
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end2, "unchanged");

        // Asking for the latest end still works.
        get(&r.store, SCOPE, page(0), end3).expect("the latest");
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end3);
    }

    /// A log source that serves real chunks but reports a durable LSN
    /// below what it served — a broken §4.4 promise 1.
    struct LyingSource(Arc<MemLogStore>);

    impl LogSource for LyingSource {
        fn read_log<'a>(
            &'a self,
            ctx: &'a OpCtx<'_>,
            scope: ScopeId,
            from: Lsn,
            max_bytes: usize,
        ) -> LocalBoxFuture<'a, Result<cascade_storage_api::types::LogChunk, StoreError>> {
            Box::pin(async move {
                let mut chunk = self.0.read_log(ctx, scope, from, max_bytes).await?;
                chunk.durable = Lsn(0);
                Ok(chunk)
            })
        }

        fn subscribe(
            &self,
            ctx: &OpCtx<'_>,
            scope: ScopeId,
            from: Lsn,
        ) -> Box<dyn LogSubscription> {
            self.0.subscribe(ctx, scope, from)
        }

        fn set_retained_from<'a>(
            &'a self,
            ctx: &'a OpCtx<'_>,
            scope: ScopeId,
            holder: RetentionHolder,
            lsn: Lsn,
        ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
            self.0.set_retained_from(ctx, scope, holder, lsn)
        }

        fn release_holder<'a>(
            &'a self,
            ctx: &'a OpCtx<'_>,
            scope: ScopeId,
            holder: RetentionHolder,
        ) -> LocalBoxFuture<'a, Result<(), StoreError>> {
            self.0.release_holder(ctx, scope, holder)
        }

        fn retained_floor(&self, scope: ScopeId) -> Result<Lsn, StoreError> {
            self.0.retained_floor(scope)
        }

        fn retention_holders(
            &self,
            scope: ScopeId,
        ) -> Result<Vec<cascade_storage_api::HolderReport>, StoreError> {
            self.0.retention_holders(scope)
        }

        fn append_before_time<'a>(
            &'a self,
            ctx: &'a OpCtx<'_>,
            scope: ScopeId,
            ts: Hlc,
        ) -> LocalBoxFuture<'a, Result<Lsn, StoreError>> {
            self.0.append_before_time(ctx, scope, ts)
        }
    }

    /// "No non-durable record is ever applied" is the store's own promise,
    /// so it does not take the log source's word for it: a chunk that
    /// reaches past the durable LSN it reports is damage, nothing of it is
    /// applied, and the scope stays refused.
    #[test]
    fn a_chunk_past_the_durable_lsn_it_reports_is_refused() {
        let dev = Arc::new(MemBlockDevice::new());
        let log = Arc::new(MemLogStore::new());
        let source: Arc<dyn LogSource> = Arc::new(LyingSource(log.clone()));
        let store = with_ctx(|ctx| {
            block_on(async {
                let store = PageStore::open(dev, source, HeapInsertRedo::new(), Config::default())
                    .await
                    .expect("opens");
                store
                    .attach(ctx, SCOPE, None, KEY)
                    .await
                    .expect("attaches");
                log.create_scope(ctx, SCOPE, Epoch(1), KEY)
                    .await
                    .expect("log scope");
                log.open_writer(ctx, SCOPE, Epoch(1)).await.expect("opens writer");
                store
            })
        });
        let end = group(&log, 0, 1, &[b"row"]);

        for _ in 0..2 {
            assert!(
                matches!(
                    get(&store, SCOPE, page(0), end),
                    Err(StoreError::Corruption { .. })
                ),
                "served past the durable LSN it reports"
            );
        }
        assert_eq!(
            store.stats(SCOPE).unwrap().ingested,
            Lsn(0),
            "nothing of the chunk was applied"
        );
        assert!(
            matches!(
                get(&store, SCOPE, page(0), Lsn(0)),
                Err(StoreError::Corruption { .. })
            ),
            "and the scope stays refused"
        );
    }

    /// §4.5 promise 2: no non-durable record is ever applied.
    #[test]
    fn nothing_above_the_durable_lsn_is_applied() {
        let r = rig(Config::default());
        let end = group_of(&r.log, 0, 1, &[cell_for(1, b"row")], false); // accepted, not flushed
        assert!(matches!(
            get(&r.store, SCOPE, page(0), end),
            Err(StoreError::BeyondDurable { durable: Lsn(0) })
        ));
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, Lsn(0));
        with_ctx(|ctx| block_on(r.log.wait_durable(ctx, SCOPE, end))).expect("flushes");
        get(&r.store, SCOPE, page(0), end).expect("durable now");
    }

    /// §4.5 promise 4, and the scope checks every entry point shares.
    #[test]
    fn an_unwritten_page_is_zero_and_an_unknown_scope_is_refused() {
        let r = rig(Config::default());
        let img = get(&r.store, SCOPE, page(40), Lsn(0)).expect("unwritten");
        assert!(img.buf.as_slice().iter().all(|&b| b == 0));
        assert_eq!(img.page_lsn, Lsn(0));
        assert!(matches!(r.store.materialized_lsn(SCOPE), Ok(m) if m == Lsn(0)));
        assert!(matches!(r.store.oldest_readable_lsn(SCOPE), Ok(o) if o == Lsn(0)));
        for scope in [OTHER, ScopeId(u64::MAX)] {
            assert!(
                matches!(get(&r.store, scope, page(0), Lsn(0)), Err(StoreError::UnknownScope(s)) if s == scope)
            );
            assert!(matches!(
                r.store.materialized_lsn(scope),
                Err(StoreError::UnknownScope(s)) if s == scope
            ));
            assert!(r.store.stats(scope).is_err());
            assert!(flush(&r.store, scope).is_err());
        }
    }

    /// §4.5 promise 5: only the newest version of a page is held, so an
    /// older one is `TooOld` — never a silently newer answer.
    #[test]
    fn a_read_as_of_an_older_lsn_serves_that_moment_through_the_chain() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"one"]);
        let end2 = group(&r.log, end1.0, 2, &[b"two"]);
        // As of NOW: both cells are on the page, the page LSN stamped by
        // the last APPLIED record (commits are page-neutral — it is below
        // the log's end), and `oldest_readable` is the ingested LSN.
        let img = get(&r.store, SCOPE, page(0), end2).expect("current");
        assert!(img.page_lsn.0 > end1.0 && img.page_lsn.0 <= end2.0);
        assert!(
            matches!(r.store.oldest_readable_lsn(SCOPE), Ok(oldest) if oldest == end2),
            "anything at or above the ingested LSN is servable"
        );
        // §6.4's chain slice, pinned: as of END1 the page carries exactly
        // the FIRST record — the second insert (end > at_lsn) is excluded,
        // and the answer is that moment's page, never a newer one. (The
        // eager pre-chain store answered `TooOld` here; the chain serves
        // the past, which is the point of it.)
        let as_of_end1 = get(&r.store, SCOPE, page(0), end1).expect("as-of end1");
        assert!(as_of_end1.page_lsn.0 > Lsn(0).0 && as_of_end1.page_lsn.0 <= end1.0);
        assert_eq!(&as_of_end1.buf.as_slice()[PAGE_SIZE - 3..], b"one", "exactly the first cell");
        assert!(
            img.buf.as_slice().windows(3).any(|w| w == b"two"),
            "the current page has both cells (cells stack downward — do not pin positions)"
        );

        // As of BEFORE the page existed: zeros (§4.5 promise 4).
        let before = get(&r.store, SCOPE, page(0), Lsn(0)).expect("as of zero");
        assert!(before.buf.as_slice().iter().all(|&b| b == 0));

        // A page the later records did not touch is still exactly itself.
        get(&r.store, SCOPE, page(9), end1).expect("untouched page");

        // `TooOld` survives where the CHAIN cannot reach: after a flush
        // the BASE image is stamped past `end1`, and a request below it
        // has no answer (§6.5's versions are that answer, later).
        flush(&r.store, SCOPE).expect("materializes");
        assert!(
            matches!(get(&r.store, SCOPE, page(0), end1), Err(StoreError::TooOld { oldest }) if oldest == end2),
            "below the materialized base there is no answer"
        );
    }

    /// The dirty bound is ingest's own backpressure. Nobody calls `flush`,
    /// yet the manifest advances — at a record boundary — and pages come
    /// back from disk.
    #[test]
    fn ingest_flushes_itself_at_the_dirty_bound() {
        let config = Config {
            cache_pages: 0,
            max_dirty_pages: 2,
            ..Config::default()
        };
        let r = rig(config);
        let big = [b'b'; 3000];
        let mut at = 0u64;
        let mut ends = Vec::new();
        for i in 0..5u64 {
            at = group(&r.log, at, i + 1, &[&big]).0;
            ends.push(at);
        }
        // Ingest without reading a page: a read would cache the page it
        // reads, and this is about what ingest alone leaves behind.
        with_ctx(|ctx| block_on(r.store.catch_up(ctx, SCOPE, Lsn(at)))).expect("ingests");

        // Two 3026-byte cells fill a page. The third insert opens page 1
        // and makes TWO chained pages, so the bound fires at the next
        // record's pre-check and pages 0+1 materialize. The fourth joins
        // page 1; the fifth opens page 2 — two chained pages again — and
        // the commit after it flushes. Everything materializes through
        // the log's end; nothing stays dirty; nothing clean is cached.
        // materialized = the log's end AT THE FLUSH: the page-neutral
        // commit ingested after the flush's pre-check does not advance it
        // (the next flush will — nothing pends in any chain).
        let stats = r.store.stats(SCOPE).unwrap();
        assert_eq!(stats.materialized, Lsn(ends[3] + INS));
        assert_eq!(stats.dirty_pages, 0);
        assert_eq!(stats.cached_pages, 0, "nothing clean is cached");

        let expect_cells = |page_no: u32, xids: &[u64]| {
            let img = get(&r.store, SCOPE, page(page_no), Lsn(at)).expect("read back from disk");
            let view = PageView::parse(img.buf.as_slice().try_into().expect("page-sized"))
                .expect("a valid heap page");
            assert_eq!(view.slot_count(), xids.len(), "page {page_no}");
            for (slot, xid) in xids.iter().enumerate() {
                assert_eq!(
                    view.cell(slot).unwrap().xmin,
                    VersionWord::uncommitted(TxnId(*xid)),
                    "page {page_no}, slot {slot}"
                );
            }
        };
        expect_cells(0, &[1, 2]);
        expect_cells(1, &[3, 4]);
        expect_cells(2, &[5]);
    }

    /// A log already truncated below what the page store needs cannot be
    /// ingested. The scope fails, says so, and keeps saying so.
    #[test]
    fn a_truncated_log_fails_ingest_loudly_and_stays_failed() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"first"]);
        get(&r.store, SCOPE, page(0), end1).expect("ingests");
        flush(&r.store, SCOPE).expect("flushes");
        let end2 = group(&r.log, end1.0, 2, &[b"second"]);
        // Someone else's holder moves the floor past what this store has
        // materialized.
        with_ctx(|ctx| {
            block_on(
                r.log
                    .set_retained_from(ctx, SCOPE, RetentionHolder::Archive, end2),
            )
        })
        .expect("registers");
        for _ in 0..2 {
            assert!(
                matches!(get(&r.store, SCOPE, page(0), end2), Err(StoreError::Truncated { floor }) if floor == end2)
            );
        }
        let stats = r.store.stats(SCOPE).unwrap();
        assert_eq!(
            (stats.ingested, stats.materialized),
            (end1, end1),
            "the scope stopped where it was consistent"
        );
    }

    /// A malformed record — its CRC passed, its cell is not a cell — stops
    /// ingest at the record's start and is reported as damage there, on
    /// every later call.
    #[test]
    fn a_malformed_record_fails_ingest_naming_the_lsn() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"fine"]);
        get(&r.store, SCOPE, page(0), end1).expect("ingests");

        // A HEAP_INSERT whose cell's length prefix lies. The encoder stamps
        // the record's CRC over the bytes it is given, so the log's framing
        // accepts it; only redo can tell.
        let mut broken = cell_for(2, b"broken");
        broken[..2].copy_from_slice(&3u16.to_le_bytes());
        let end2 = group_of(&r.log, end1.0, 2, &[broken], true);

        for _ in 0..2 {
            assert!(
                matches!(get(&r.store, SCOPE, page(0), end2), Err(StoreError::Corruption { what: CorruptionSite::LogFrame { scope, at } }) if scope == SCOPE && at == end1),
                "damage is named at the record's start, and keeps being"
            );
        }
        assert_eq!(
            r.store.stats(SCOPE).unwrap().ingested,
            end1,
            "ingest stopped at the record's start"
        );
        // A failed scope refuses every read, even one below the LSN it
        // reached: the failure is the answer, not a half-current page. So
        // the pending state is inspected through the store's chains: the
        // fine record is chained to page 0, and the broken record — which
        // stopped ingest before routing — chained nothing anywhere.
        assert!(matches!(
            get(&r.store, SCOPE, page(0), end1),
            Err(StoreError::Corruption { .. })
        ));
        let chains = {
            let st = r.store.st();
            let s = &st.scopes[&SCOPE];
            (s.chains.len(), s.chains.get(&page(0)).map(|c| c.len()).unwrap_or(0))
        };
        assert_eq!(chains, (1, 1), "the broken record touched nothing");
    }

    /// A record type this build does not know is refused too. The store
    /// cannot know whether such a record touches a page, so skipping it
    /// could silently drop a page change.
    #[test]
    fn an_unknown_record_type_is_refused_not_skipped() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"fine"]);
        get(&r.store, SCOPE, page(0), end1).expect("ingests");

        // A COMMIT whose type byte is rewritten to one nothing defines,
        // CRC-restamped.
        let mut stranger = encode_with_flags(
            &WalRecord::CommitTxn {
                xid: 2,
                commit_ts: Hlc(1),
            },
            Lsn(end1.0),
            1,
            FLAG_GROUP_END,
        );
        let n = stranger.len();
        stranger[8] = 200;
        let sum = crc32fast::hash(&stranger[..n - 4]);
        stranger[n - 4..].copy_from_slice(&sum.to_le_bytes());
        with_ctx(|ctx| {
            block_on(async {
                let meta = AppendMeta {
                    max_commit_ts: None,
                    writer_durable: Lsn(0),
                };
                r.log
                    .append(ctx, SCOPE, Epoch(1), end1, &stranger, meta)
                    .await
                    .expect("the log store is payload-blind and accepts it");
                r.log
                    .wait_durable(ctx, SCOPE, Lsn(end1.0 + n as u64))
                    .await
                    .expect("flushes");
            })
        });
        let end2 = Lsn(end1.0 + n as u64);
        assert!(matches!(
            get(&r.store, SCOPE, page(0), end2),
            Err(StoreError::Unsupported(_))
        ));
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end1);
    }

    /// S19 at page-store scale: a failed sync fails the scope's flushes for
    /// the life of the instance, and `open` will not build on the file.
    #[test]
    fn a_failed_sync_fails_the_scope_until_reopen() {
        let r = rig(Config::default());
        let end = group(&r.log, 0, 1, &[b"row"]);
        get(&r.store, SCOPE, page(0), end).expect("ingests");
        r.dev.inject_sync_failure();
        let first = flush(&r.store, SCOPE);
        assert!(matches!(&first, Err(StoreError::Io(_))), "got {first:?}");
        let again = flush(&r.store, SCOPE);
        assert!(
            matches!(&again, Err(StoreError::Io(_))),
            "refused again, without going near the device"
        );
        // Reads still serve what is in memory.
        get(&r.store, SCOPE, page(0), end).expect("reads from memory");
        let reopened = reopen(r.dev.clone(), r.log.clone(), Config::default());
        assert!(
            matches!(&reopened, Err(StoreError::Io(_))),
            "open refuses the poisoned doublewrite file"
        );
    }

    #[test]
    fn detach_deletes_the_scopes_pages_and_open_sweeps_orphans() {
        let r = rig(Config::default());
        let end = group(&r.log, 0, 1, &[b"row"]);
        get(&r.store, SCOPE, page(0), end).unwrap();
        flush(&r.store, SCOPE).unwrap();
        let present = names(&r.dev);
        assert!(present.contains(&"pg-7-1".to_string()));
        assert!(present.contains(&"pgm-7-1".to_string()));
        assert!(present.contains(&"pg-MANIFEST".to_string()));

        with_ctx(|ctx| block_on(r.store.detach(ctx, SCOPE))).expect("detaches");
        assert!(names(&r.dev).iter().all(|n| !n.starts_with("pg-7-") && !n.starts_with("pgm-7-")));
        assert!(matches!(
            get(&r.store, SCOPE, page(0), end),
            Err(StoreError::UnknownScope(s)) if s == SCOPE
        ));
        // A scope the manifest no longer lists stays detached.
        let again = reopen(r.dev.clone(), r.log.clone(), Config::default()).expect("reopens");
        assert!(matches!(
            again.materialized_lsn(SCOPE),
            Err(StoreError::UnknownScope(s)) if s == SCOPE
        ));

        // A detach interrupted before its file removal leaves orphans.
        with_ctx(|ctx| {
            block_on(again.dev.local().open(ctx, &FileName("pg-7-1".into()), true))
        })
        .unwrap();
        with_ctx(|ctx| {
            block_on(again.dev.local().open(ctx, &FileName("pgm-7-1".into()), true))
        })
        .unwrap();
        let swept = reopen(r.dev.clone(), r.log.clone(), Config::default()).expect("reopens");
        assert_eq!(swept.open_report().removed_orphan_files, 2);
        assert!(!names(&r.dev).iter().any(|n| n.ends_with("-7-1")));
    }

    #[test]
    fn open_refuses_pages_it_cannot_vouch_for() {
        // Pages with no manifest: the LSN they are a replay through is lost.
        let dev = Arc::new(MemBlockDevice::new());
        let log = Arc::new(MemLogStore::new());
        with_ctx(|ctx| block_on(dev.local().open(ctx, &FileName("pg-7-1".into()), true)))
            .unwrap();
        let err = reopen(dev, log, Config::default()).err().expect("refuses");
        assert!(matches!(
            err,
            StoreError::Corruption {
                what: CorruptionSite::Manifest
            }
        ));

        // A listed segment whose image file has gone.
        let r = rig(Config::default());
        let end = group(&r.log, 0, 1, &[b"row"]);
        get(&r.store, SCOPE, page(0), end).unwrap();
        flush(&r.store, SCOPE).unwrap();
        with_ctx(|ctx| block_on(r.dev.local().remove(ctx, &FileName("pg-7-1".into())))).unwrap();
        let err = reopen(r.dev.clone(), r.log.clone(), Config::default())
            .err()
            .expect("refuses");
        assert!(matches!(
            err,
            StoreError::Corruption {
                what: CorruptionSite::Page { scope, page }
            } if scope == SCOPE && page.segment == SEGMENT
        ));
    }

    #[test]
    fn config_bounds_are_checked_before_the_store_opens() {
        assert_eq!(Config::default().validate(), Ok(()));
        let defaults = Config::default();
        let bad = Config {
            max_dirty_pages: defaults.dw_capacity() + 1,
            ..defaults.clone()
        };
        assert_eq!(bad.validate(), Err(ConfigError::DirtyPagesExceedDoublewrite));
        for blocks in [0usize, 65] {
            let bad = Config {
                dw_header_blocks: blocks,
                ..defaults.clone()
            };
            assert_eq!(bad.validate(), Err(ConfigError::DoublewriteHeaderOutOfRange));
        }
        let bad = Config {
            max_dirty_pages: 0,
            ..defaults.clone()
        };
        assert_eq!(bad.validate(), Err(ConfigError::DirtyBoundBelowOne));
        let bad = Config {
            read_chunk_bytes: 100,
            ..defaults
        };
        assert_eq!(bad.validate(), Err(ConfigError::ReadChunkTooSmall));

        let dev = Arc::new(MemBlockDevice::new());
        let err = reopen(dev, Arc::new(MemLogStore::new()), bad).err().unwrap();
        assert!(matches!(err, StoreError::Unsupported(_)));
    }

    #[test]
    fn read_floors_register_per_reader() {
        let r = rig(Config::default());
        with_ctx(|ctx| {
            block_on(async {
                r.store
                    .set_read_floor(ctx, SCOPE, ReaderId(1), Lsn(10))
                    .await
                    .expect("registers");
                r.store
                    .set_read_floor(ctx, SCOPE, ReaderId(2), Lsn(20))
                    .await
                    .expect("registers");
                assert!(matches!(
                    r.store.set_read_floor(ctx, OTHER, ReaderId(1), Lsn(10)).await,
                    Err(StoreError::UnknownScope(_))
                ));
            })
        });
    }

    /// S3: one object shared by every core; its futures stay on their core.
    #[test]
    fn the_store_is_one_object_shared_by_every_core() {
        assert_impl_all!(Store: Send, Sync);
        assert_impl_all!(HeapInsertRedo: Send, Sync);
        assert_impl_all!(PageData: Send, Sync);
    }

    /// Rewrites a v3-encoded byte run into v2 — the version field changes,
    /// the flags byte goes back to being a reserved zero, and each record's
    /// CRC is re-stamped. v2 still decodes, every record its own group of
    /// one (S16's compat half).
    fn rewritten_v2(bytes: Vec<u8>) -> Vec<u8> {
        let mut out = bytes;
        let mut at = 0usize;
        while at < out.len() {
            let f = walk(&out[at..]).expect("v3 frames before the rewrite");
            let end = at + f.total;
            out[at + 4..at + 8].copy_from_slice(&V2_FORMAT_VERSION.to_le_bytes());
            let sum = crc32fast::hash(&out[at..end - 4]);
            out[end - 4..end].copy_from_slice(&sum.to_le_bytes());
            at = end;
        }
        out
    }

    /// A log written in format version 2 — pre-flags bytes — replays into
    /// pages exactly like v3: decode accepts it, every record is its own
    /// group of one, and the framing check accepts the group for the same
    /// reason. The next v3 group continues the same scope without a seam.
    #[test]
    fn v2_records_ingest_and_materialize_like_v3() {
        let r = rig(Config::default());
        // A v2 mini-transaction: the commit carries no flags byte, because
        // in v2 that byte was still reserved zero.
        let v2 = rewritten_v2({
            let ins = encode(
                &WalRecord::HeapInsert {
                    xid: 1,
                    segment: SEGMENT,
                    cell: cell_for(1, b"ancient row"),
                },
                Lsn(0),
                1,
            );
            let com = encode(
                &WalRecord::CommitTxn {
                    xid: 1,
                    commit_ts: Hlc(1),
                },
                Lsn(ins.len() as u64),
                1,
            );
            let mut b = ins;
            b.extend(com);
            b
        });
        with_ctx(|ctx| {
            block_on(async {
                r.log
                    .append(ctx, SCOPE, Epoch(1), Lsn(0), &v2, AppendMeta {
                        max_commit_ts: Some(Hlc(1)),
                        writer_durable: Lsn(0),
                    })
                    .await
                    .expect("the framing accepts a v2 group");
                r.log
                    .wait_durable(ctx, SCOPE, Lsn(v2.len() as u64))
                    .await
                    .expect("flushes");
            })
        });
        let end = Lsn(v2.len() as u64);
        let img = get(&r.store, SCOPE, page(0), end).expect("reads");
        let view = PageView::parse(img.buf.as_slice().try_into().expect("page-sized")).unwrap();
        assert_eq!(view.slot_count(), 1);
        assert_eq!(img.page_lsn.0, 36 + 4 + (26 + 11) + 4, "the insert's end");
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end);

        // And a v3 group continues the same scope without a seam.
        let end3 = group(&r.log, end.0, 2, &[b"modern row"]);
        let img = get(&r.store, SCOPE, page(0), end3).expect("reads");
        let view = PageView::parse(img.buf.as_slice().try_into().expect("page-sized")).unwrap();
        assert_eq!(view.slot_count(), 2, "both rows, one v2 and one v3");
    }

    /// The no-txn housekeeping records that exist — the closed-timestamp
    /// heartbeat and the HLC high-water mark — are page-neutral: ingest
    /// advances past them, the restart point follows, and the page they
    /// ride along with is untouched.
    #[test]
    fn housekeeping_records_ingest_without_touching_pages() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"row"]);
        get(&r.store, SCOPE, page(0), end1).expect("ingests");
        flush(&r.store, SCOPE).expect("the insert's page lands");

        let mut bytes = encode(
            &WalRecord::ClosedTsHeartbeat { closed_ts: 77 },
            Lsn(end1.0),
            1,
        );
        let hw = encode_with_flags(
            &WalRecord::HlcHighWater { max_issued: 88 },
            Lsn(end1.0 + bytes.len() as u64),
            1,
            FLAG_GROUP_END,
        );
        bytes.extend(hw);
        with_ctx(|ctx| {
            block_on(async {
                r.log
                    .append(ctx, SCOPE, Epoch(1), end1, &bytes, AppendMeta {
                        max_commit_ts: None,
                        writer_durable: Lsn(0),
                    })
                    .await
                    .expect("appends");
                r.log
                    .wait_durable(ctx, SCOPE, Lsn(end1.0 + bytes.len() as u64))
                    .await
                    .expect("flushes");
            })
        });
        let end2 = Lsn(end1.0 + bytes.len() as u64);

        let img = get(&r.store, SCOPE, page(0), end2).expect("reads");
        let view = PageView::parse(img.buf.as_slice().try_into().expect("page-sized")).unwrap();
        assert_eq!(view.slot_count(), 1, "nothing was added to the page");
        assert_eq!(img.page_lsn, Lsn(36 + 4 + (26 + 3) + 4), "the page is exactly as it was");
        assert_eq!(r.store.stats(SCOPE).unwrap().ingested, end2, "ingest advanced");
        let outcome = flush(&r.store, SCOPE);
        assert!(
            matches!(&outcome, Ok(FlushOutcome::Advanced { materialized }) if *materialized == end2),
            "got {outcome:?}"
        );
    }

    /// Review: a chunk ENTIRELY behind the reader's pull is skipped, not
    /// re-applied — the overlap rule's extreme case. The pushed chunk
    /// carries group 1's exact bytes after the scope has ingested past
    /// it: nothing is double-applied, `ingested` answers the fresher
    /// value, and the pages are unchanged. (The scheduler's Resync
    /// hand-off above this is unreachable with the real log source — its
    /// chunks always reach the durable LSN — and lives in bg.rs as
    /// contract code for shorter-chunked sources.)
    #[test]
    fn a_fully_stale_pushed_chunk_is_skipped() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"row-1"]);
        let end2 = group(&r.log, end1.0, 2, &[b"row-2"]);
        with_ctx(|ctx| block_on(r.store.catch_up(ctx, SCOPE, end2))).expect("catches up");
        let img_before = get(&r.store, SCOPE, page(0), end2).expect("reads");

        // Group 1's exact bytes, re-served from behind.
        let cell = cell_for(1, b"row-1");
        let ins = encode(
            &WalRecord::HeapInsert {
                xid: 1,
                segment: SEGMENT,
                cell,
            },
            Lsn(0),
            1,
        );
        let com = encode_with_flags(
            &WalRecord::CommitTxn {
                xid: 1,
                commit_ts: Hlc(0),
            },
            Lsn(ins.len() as u64),
            1,
            FLAG_GROUP_END,
        );
        let mut bytes = ins;
        bytes.extend(com);
        let chunk = LogChunk {
            start: Lsn(0),
            bytes,
            end: end1,
            durable: end2,
        };
        let progress = with_ctx(|_ctx| {
            block_on(r.store.ingest_pushed(SCOPE, chunk))
        })
        .expect("a stale chunk is skipped, not an error");
        assert!(
            matches!(progress, Progress::Done { ingested } if ingested == end2),
            "the fresher ingested LSN answers: {progress:?}"
        );
        let img_after = get(&r.store, SCOPE, page(0), end2).expect("reads");
        assert_eq!(
            img_after.buf.as_slice(),
            img_before.buf.as_slice(),
            "nothing was applied twice"
        );
        assert_eq!(img_after.page_lsn, img_before.page_lsn);
    }

    /// Review: the push path refuses a chunk that STARTS past the
    /// scope's ingested LSN — a source that skips ahead would otherwise
    /// leave a silent gap (the pull path gets this check from its own
    /// `from`). An unchecked chunk must not advance `stats.durable`
    /// either: the bookkeeping happens after the checks.
    #[test]
    fn a_pushed_chunk_that_skips_ahead_is_damage() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"row-1"]);
        let chunk = LogChunk {
            start: Lsn(end1.0 + 100),
            bytes: b"whatever".to_vec(),
            end: Lsn(end1.0 + 108),
            durable: Lsn(end1.0 + 108),
        };
        let e = with_ctx(|_ctx| {
            block_on(r.store.ingest_pushed(SCOPE, chunk))
        })
        .expect_err("a gap is damage");
        assert!(
            matches!(e, StoreError::Corruption { .. }),
            "got {e:?}"
        );
        assert_eq!(
            r.store.stats(SCOPE).unwrap().durable,
            None,
            "an unchecked chunk advanced nothing"
        );
    }

    /// R4: a batch never folds past the scope's lowest registered read
    /// floor. A reader registers a floor after the FIRST group, and the
    /// scope then INGESTS PAST it (records 2 and 3 pending above the
    /// floor) before any flush runs. The flush covers only the records
    /// below the floor: the materialized LSN stays at or below it, the
    /// chains still hold the withheld records (the batch did not fold
    /// them), a read AT the floor answers byte-for-byte what the
    /// pre-flush memory answered, and moving the floor forward lets the
    /// next batch fold the rest.
    #[test]
    fn a_batch_never_folds_past_a_read_floor() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"row-1"]);
        let end2 = group(&r.log, end1.0, 2, &[b"row-2"]);
        let end3 = group(&r.log, end2.0, 3, &[b"row-3"]);
        with_ctx(|ctx| {
            block_on(r.store.set_read_floor(ctx, SCOPE, ReaderId(1), end1)).expect("floor");
        });
        // Ingest PAST the floor: the chains now hold records 2 and 3,
        // which the floor must protect. (The pre-floor read ingests
        // exactly to the floor, so it runs before the catch-up.)
        let before = get(&r.store, SCOPE, page(0), end1).expect("pre-floor read");
        with_ctx(|ctx| block_on(r.store.catch_up(ctx, SCOPE, end3))).expect("ingests past the floor");

        flush(&r.store, SCOPE).expect("flushes");

        let stats = r.store.stats(SCOPE).expect("stats");
        assert!(
            stats.materialized <= end1,
            "materialized {:?} folded past the floor {end1:?}",
            stats.materialized
        );
        assert!(
            stats.dirty_pages >= 1,
            "the records above the floor are still pending"
        );
        // A read at the floor is answered exactly as before the flush,
        // and a read at the ingested LSN sees the whole replay.
        let at_floor = get(&r.store, SCOPE, page(0), end1).expect("read at the floor");
        assert_eq!(at_floor.page_lsn, before.page_lsn, "the floor's version held");
        assert_eq!(at_floor.buf.as_slice(), before.buf.as_slice(), "byte-equal at the floor");
        let _ = get(&r.store, SCOPE, page(0), end3).expect("read at the ingested LSN");

        // Moving the floor forward releases the withheld records: the
        // next batch folds them and the materialized LSN reaches them.
        with_ctx(|ctx| {
            block_on(r.store.set_read_floor(ctx, SCOPE, ReaderId(1), end3)).expect("floor");
        });
        flush(&r.store, SCOPE).expect("flushes");
        let stats = r.store.stats(SCOPE).expect("stats");
        assert!(
            stats.materialized >= end3,
            "materialized {:?} never reached {end3:?} after the floor moved",
            stats.materialized
        );
        let _ = get(&r.store, SCOPE, page(0), end3).expect("read after the fold");
    }

    /// A floor registered BELOW what is already materialized (a lagging
    /// reader) must not move the materialized LSN backwards: `covered`
    /// never drops under it. The pre-fix snapping clamped `covered` to the
    /// raw floor, and the empty batch then persisted that lower LSN.
    #[test]
    fn a_floor_below_materialized_never_moves_it_back() {
        let r = rig(Config::default());
        let end1 = group(&r.log, 0, 1, &[b"row-1"]);
        let end2 = group(&r.log, end1.0, 2, &[b"row-2"]);
        with_ctx(|ctx| block_on(r.store.catch_up(ctx, SCOPE, end1))).expect("ingests");
        flush(&r.store, SCOPE).expect("flushes");
        assert_eq!(r.store.stats(SCOPE).expect("stats").materialized, end1);

        with_ctx(|ctx| {
            block_on(r.store.set_read_floor(ctx, SCOPE, ReaderId(1), Lsn(1))).expect("floor");
        });
        with_ctx(|ctx| block_on(r.store.catch_up(ctx, SCOPE, end2))).expect("ingests");
        flush(&r.store, SCOPE).expect("flushes");
        let stats = r.store.stats(SCOPE).expect("stats");
        assert!(
            stats.materialized >= end1,
            "materialized moved back to {:?} under a floor below it",
            stats.materialized
        );
        let _ = get(&r.store, SCOPE, page(0), end2).expect("reads at the ingested LSN");
    }
}
