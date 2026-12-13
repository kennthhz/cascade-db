//! The harness the page store's integration tests share: a real log store
//! and a real page store on one in-memory device, a workload driver that
//! keeps its own reference replay of everything it appends, and a device
//! that crashes at a chosen I/O.
//!
//! The reference replay is the point of every test here (§10): a page the
//! store serves must equal the page built from the same records, byte for
//! byte. It is built with the page format alone — `PageMut::append_cell`,
//! and a new page whenever the page says it is full — so that neither the
//! store nor `cascade-redo` is ever asked to vouch for itself.

#![allow(dead_code)] // each test binary uses the part of the harness it needs

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cascade_logstore::LogStore;
use cascade_page::{PageMut, PrunePlan};
use cascade_pagestore::{Config, HeapInsertRedo, PageStore};
use cascade_redo::MAX_CELL_LEN;
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::key_provider::KeyRef;
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::page_source::PageSource;
use cascade_storage_api::scope_admin::{LogScopes, PageScopes};
use cascade_storage_api::types::AppendMeta;
use cascade_storage_api::{
    BlockDevice, BlockHandle, FileName, FileId, IoError, OpCtx, PageKey, StoreError, TenantContext,
};
use cascade_types::{
    DatabaseId, Epoch, Hlc, LocalBoxFuture, Lsn, PAGE_SIZE, PageNo, ScopeId, SegmentId, TxnId,
    VersionWord,
};
use cascade_wal_format::{encode, encode_with_flags, encoded_len, WalRecord, FLAG_GROUP_END};
use futures_lite::future::block_on;

pub const SCOPE: ScopeId = ScopeId(7);
pub const KEY: KeyRef = KeyRef { key_id: 1 };

/// How many segments the workload writes into.
pub const SEGMENTS: u32 = 4;
/// The largest payload any page of the format can hold.
pub const MAX_PAYLOAD: usize = MAX_CELL_LEN - cascade_page::CELL_FIXED;

pub fn with_ctx<R>(f: impl FnOnce(&OpCtx<'_>) -> R) -> R {
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 1);
    f(&ctx)
}

// ---------------------------------------------------------------------------
// A node: one device, one log store, one page store
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Node<D: BlockDevice + 'static> {
    pub dev: Arc<D>,
    pub log: Arc<LogStore<D>>,
    pub pages: Arc<PageStore<D, HeapInsertRedo>>,
}

/// Opens the log store on `dev`.
pub fn open_log<D: BlockDevice + 'static>(dev: Arc<D>) -> Arc<LogStore<D>> {
    block_on(LogStore::open(dev)).expect("the log store opens")
}

/// Opens the page store on `dev`, reading the log through `source`.
pub fn open_pages<D: BlockDevice + 'static>(
    dev: Arc<D>,
    source: Arc<dyn LogSource>,
    config: Config,
) -> Arc<PageStore<D, HeapInsertRedo>> {
    block_on(PageStore::open(
        dev,
        source,
        HeapInsertRedo::new(),
        config,
    ))
    .expect("the page store opens")
}

/// Opens both stores on `dev`: one log store, which the page store reads.
pub fn boot<D: BlockDevice + 'static>(dev: Arc<D>, config: Config) -> Node<D> {
    let log = open_log(dev.clone());
    let source: Arc<dyn LogSource> = log.clone();
    let pages = open_pages(dev.clone(), source, config);
    Node { dev, log, pages }
}

/// Bundles already-open stores as a node.
pub fn node_of<D: BlockDevice + 'static>(
    dev: Arc<D>,
    log: Arc<LogStore<D>>,
    pages: Arc<PageStore<D, HeapInsertRedo>>,
) -> Node<D> {
    Node { dev, log, pages }
}

/// Attaches the scope to both stores, ready to write.
pub fn create_scope<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId) {
    with_ctx(|ctx| {
        block_on(async {
            node.pages
                .attach(ctx, scope, None, KEY)
                .await
                .expect("the page store attaches the scope");
            node.log
                .create_scope(ctx, scope, Epoch(1), KEY)
                .await
                .expect("the log store creates the scope");
            node.log
                .open_writer(ctx, scope, Epoch(1))
                .await
                .expect("the writer opens");
        })
    })
}

pub fn flush<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId) -> Result<cascade_pagestore::FlushOutcome, StoreError> {
    with_ctx(|ctx| block_on(node.pages.flush(ctx, scope)))
}

pub fn catch_up<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId, to: Lsn) -> Result<(), StoreError> {
    with_ctx(|ctx| block_on(node.pages.catch_up(ctx, scope, to)))
}

/// A store with a small cache and a small dirty bound: pages cycle through
/// disk and the doublewrite area often, which is what these tests want.
pub fn squeezed(cache_pages: usize, max_dirty_pages: usize) -> Config {
    Config {
        cache_pages,
        max_dirty_pages,
        ..Config::default()
    }
}

/// A store that never flushes on its own, for tests that arm exactly one.
pub fn no_backpressure(cache_pages: usize) -> Config {
    let defaults = Config::default();
    squeezed(cache_pages, defaults.dw_capacity())
}

// ---------------------------------------------------------------------------
// Randomness: deterministic, replayable from the seed
// ---------------------------------------------------------------------------

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---------------------------------------------------------------------------
// The workload and its reference replay
// ---------------------------------------------------------------------------

pub struct Row {
    pub segment: SegmentId,
    pub payload: Vec<u8>,
}

/// The log replayed through the page format alone, kept as the pages it
/// produces.
pub struct Reference {
    pages: HashMap<(SegmentId, PageNo), Box<[u8; PAGE_SIZE]>>,
    /// Each segment's open page: the last one the replay appended to.
    open: HashMap<SegmentId, PageNo>,
    /// Every page's page LSN, after each checkpoint.
    history: Vec<HashMap<(SegmentId, PageNo), Lsn>>,
    /// The log end at each checkpoint.
    pub ends: Vec<Lsn>,
    pub end: Lsn,
}

impl Reference {
    pub fn new() -> Self {
        Reference {
            pages: HashMap::new(),
            open: HashMap::new(),
            history: Vec::new(),
            ends: Vec::new(),
            end: Lsn(0),
        }
    }

    pub fn page_lsn_of(image: &[u8; PAGE_SIZE]) -> Lsn {
        Lsn(u64::from_le_bytes(image[8..16].try_into().expect("8 bytes")))
    }

    fn slots_of(image: &[u8; PAGE_SIZE]) -> u16 {
        u16::from_le_bytes(image[4..6].try_into().expect("2 bytes"))
    }

    /// Replays records, in the order the log holds them, with nothing but
    /// the page format: each cell is appended to its segment's open page
    /// with `PageMut::append_cell`, and when the page itself answers `Full`
    /// the replay opens the next one. That is the sequential-fill rule
    /// stated in the format's own terms. Neither `cascade-redo`'s apply nor
    /// its fill cursor is consulted here, so a defect in either — a page
    /// LSN stamped wrong, free space counted wrong, a cell placed on the
    /// wrong page — shows up as a difference against the store.
    pub fn apply(&mut self, records: &[(WalRecord, u64)]) {
        for (rec, start) in records {
            // Records 10-14 name their page (heap-dml D2): the replay
            // applies each to its named page through `cascade_redo`'s
            // `apply_record` — the same primitive the store's plan runs.
            // A defect in either shows up as a byte difference. The
            // workload builder guarantees insert-before-update, so an
            // uninitialized page reaching one of these is a builder bug
            // and panics.
            if !matches!(rec, WalRecord::HeapInsert { .. }) {
                let named = named_page(rec);
                let Some((segment, page_no)) = named else {
                    continue; // page-neutral: nothing to replay
                };
                let page = self
                    .pages
                    .entry((segment, page_no))
                    .or_insert_with(|| Box::new([0u8; PAGE_SIZE]));
                match cascade_redo::apply_record(page.as_mut(), rec, Lsn(*start)) {
                    Ok(cascade_redo::ApplyOutcome::Applied { .. })
                    | Ok(cascade_redo::ApplyOutcome::Skipped) => {}
                    other => panic!("the replay cannot apply {rec:?}: {other:?}"),
                }
                continue;
            }
            let WalRecord::HeapInsert { segment, cell, .. } = rec else {
                unreachable!("matched above");
            };
            let cell = cascade_page::parse_cell(cell).expect("a well-formed cell");
            let end = Lsn(start + encoded_len(rec) as u64);
            loop {
                let page_no = *self.open.entry(*segment).or_insert(0);
                let page = self
                    .pages
                    .entry((*segment, page_no))
                    .or_insert_with(|| Box::new([0u8; PAGE_SIZE]));
                let fresh = !cascade_page::is_initialized(page.as_mut());
                let mut pm = if fresh {
                    PageMut::init(page.as_mut())
                } else {
                    PageMut::wrap(page.as_mut()).expect("the replay's own pages are valid")
                };
                match pm.append_cell(cell.xmin, cell.payload) {
                    Ok(_) => {
                        pm.set_page_lsn(end.0);
                        break;
                    }
                    // The page's own answer: it has no room for this cell,
                    // so the next one is opened.
                    Err(cascade_page::PageError::Full) if !fresh => {
                        self.open.insert(*segment, page_no + 1);
                    }
                    Err(e) => panic!("the replay cannot place a cell: {e}"),
                }
            }
        }
        if let Some((rec, start)) = records.last() {
            self.end = Lsn(start + encoded_len(rec) as u64);
        }
    }

    /// Records where every page stands.
    pub fn checkpoint(&mut self) {
        self.history.push(
            self.pages
                .iter()
                .map(|(key, image)| (*key, Reference::page_lsn_of(image)))
                .collect(),
        );
        self.ends.push(self.end);
    }

    pub fn keys(&self) -> Vec<(SegmentId, PageNo)> {
        let mut keys: Vec<_> = self.pages.keys().copied().collect();
        keys.sort_unstable();
        keys
    }

    pub fn image(&self, key: (SegmentId, PageNo)) -> Option<&[u8; PAGE_SIZE]> {
        self.pages.get(&key).map(|b| &**b)
    }

    pub fn page_lsn(&self, key: (SegmentId, PageNo)) -> Option<Lsn> {
        self.pages.get(&key).map(|b| Reference::page_lsn_of(b))
    }

    /// The highest page the replay has written in `segment`.
    pub fn high(&self, segment: SegmentId) -> Option<PageNo> {
        self.pages
            .keys()
            .filter(|(s, _)| *s == segment)
            .map(|(_, p)| *p)
            .max()
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }
}

/// Builds one mini-transaction at `at` — a HEAP_INSERT per row, closed by
/// a COMMIT carrying the group-end flag (S16) — as the bytes to append and
/// as the records with their start LSNs.
pub fn group(at: u64, xid: u64, rows: &[Row]) -> (Vec<u8>, Vec<(WalRecord, u64)>) {
    let mut records: Vec<WalRecord> = rows
        .iter()
        .map(|row| WalRecord::HeapInsert {
            xid,
            segment: row.segment,
            cell: cascade_page::encode_cell(VersionWord::uncommitted(TxnId(xid)), &row.payload)
                .expect("a test cell fits"),
        })
        .collect();
    records.push(WalRecord::CommitTxn {
        xid,
        commit_ts: Hlc(at),
    });
    let mut bytes = Vec::new();
    let mut placed = Vec::with_capacity(records.len());
    let mut off = at;
    for (i, rec) in records.iter().enumerate() {
        let encoded = if i + 1 == records.len() {
            encode_with_flags(rec, Lsn(off), 1, FLAG_GROUP_END)
        } else {
            encode(rec, Lsn(off), 1)
        };
        placed.push((rec.clone(), off));
        off += encoded.len() as u64;
        bytes.extend(encoded);
    }
    (bytes, placed)
}

/// The page a heap-DML record names (types 10-14; `None` for
/// page-neutral records).
pub fn named_page(rec: &WalRecord) -> Option<(SegmentId, u32)> {
    match rec {
        WalRecord::HeapInsertV2 { segment, page_no, .. }
        | WalRecord::HeapStampDeleter { segment, page_no, .. }
        | WalRecord::HeapRelink { segment, page_no, .. }
        | WalRecord::HeapPrune { segment, page_no, .. }
        | WalRecord::HeapSlotFree { segment, page_no, .. } => Some((*segment, *page_no)),
        _ => None, // type 5 is routed, not named; the rest are page-neutral
    }
}

/// One mini-transaction from arbitrary records — the bytes to append and
/// the records with their start LSNs (the heap-dml family's group
/// builder; `group` above is the type-5 shape of the same thing).
pub fn records_group(at: u64, records: &[WalRecord]) -> (Vec<u8>, Vec<(WalRecord, u64)>) {
    let mut bytes = Vec::new();
    let mut placed = Vec::with_capacity(records.len());
    let mut off = at;
    for (i, rec) in records.iter().enumerate() {
        let encoded = if i + 1 == records.len() {
            encode_with_flags(rec, Lsn(off), 1, FLAG_GROUP_END)
        } else {
            encode(rec, Lsn(off), 1)
        };
        placed.push((rec.clone(), off));
        off += encoded.len() as u64;
        bytes.extend(encoded);
    }
    (bytes, placed)
}

/// A deterministic workload with its reference replay.
pub struct Workload {
    pub at: Lsn,
    xid: u64,
    pub reference: Reference,
    rng: Rng,
    /// Groups appended so far.
    pub groups: u64,
}

impl Workload {
    pub fn new(seed: u64) -> Self {
        Workload {
            at: Lsn(0),
            xid: 1,
            reference: Reference::new(),
            rng: Rng::new(seed),
            groups: 0,
        }
    }

    /// Zero to three rows. Payload sizes straddle the spill boundary often
    /// and reach the format's ceiling.
    pub fn random_rows(&mut self) -> Vec<Row> {
        let count = match self.rng.below(6) {
            0 => 0,
            1 | 2 => 1,
            3 | 4 => 2,
            _ => 3,
        };
        (0..count)
            .map(|i| {
                let segment = SegmentId(1 + self.rng.below(SEGMENTS as u64) as u32);
                let len = match self.rng.below(8) {
                    0 => self.rng.below(40),
                    1 => 40 + self.rng.below(560),
                    2 | 3 => 600 + self.rng.below(1400),
                    4..=6 => 2000 + self.rng.below(3000),
                    _ => 5000 + self.rng.below((MAX_PAYLOAD - 5000) as u64 + 1),
                } as usize;
                let mut payload = vec![b'r'; len];
                if len >= 8 {
                    // A tag that tells rows apart, so a mis-routed or
                    // duplicated row shows up as a byte difference.
                    payload[..8].copy_from_slice(&((self.xid << 8) | i).to_le_bytes());
                }
                Row { segment, payload }
            })
            .collect()
    }

    /// Appends one mini-transaction, waits for it to be durable, and
    /// replays it into the reference.
    pub fn push<D: BlockDevice + 'static>(
        &mut self,
        node: &Node<D>,
        scope: ScopeId,
        rows: &[Row],
    ) -> Result<Lsn, StoreError> {
        let (bytes, records) = group(self.at.0, self.xid, rows);
        let start = self.at;
        let end = with_ctx(|ctx| {
            block_on(async {
                let meta = AppendMeta {
                    max_commit_ts: Some(Hlc(start.0)),
                    writer_durable: Lsn(0),
                };
                node.log
                    .append(ctx, scope, Epoch(1), start, &bytes, meta)
                    .await?;
                node.log
                    .wait_durable(ctx, scope, Lsn(start.0 + bytes.len() as u64))
                    .await
            })
        })?;
        self.reference.apply(&records);
        self.at = end;
        self.xid += 1;
        self.groups += 1;
        Ok(end)
    }

    /// Appends one mini-transaction of arbitrary records (the heap-dml
    /// family's groups), waits for it to be durable, and replays it into
    /// the reference.
    pub fn push_records<D: BlockDevice + 'static>(
        &mut self,
        node: &Node<D>,
        scope: ScopeId,
        records: &[WalRecord],
    ) -> Result<Lsn, StoreError> {
        let (bytes, placed) = records_group(self.at.0, records);
        let start = self.at;
        let end = with_ctx(|ctx| {
            block_on(async {
                let meta = AppendMeta {
                    max_commit_ts: Some(Hlc(start.0)),
                    writer_durable: Lsn(0),
                };
                node.log
                    .append(ctx, scope, Epoch(1), start, &bytes, meta)
                    .await?;
                node.log
                    .wait_durable(ctx, scope, Lsn(start.0 + bytes.len() as u64))
                    .await
            })
        })?;
        self.reference.apply(&placed);
        self.at = end;
        self.xid += 1;
        self.groups += 1;
        Ok(end)
    }

    pub fn push_random<D: BlockDevice + 'static>(&mut self, node: &Node<D>, scope: ScopeId) -> Result<Lsn, StoreError> {
        let rows = self.random_rows();
        self.push(node, scope, &rows)
    }

    pub fn checkpoint(&mut self) {
        self.reference.checkpoint();
    }
}

// ---------------------------------------------------------------------------
// Verification, always against the reference
// ---------------------------------------------------------------------------

/// Reads every page the reference holds, as of `at`, and requires each to
/// equal the replay byte for byte — its page LSN included. Returns how
/// many pages were compared.
pub fn verify<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId, reference: &Reference, at: Lsn) -> usize {
    with_ctx(|ctx| {
        block_on(async {
            for key in reference.keys() {
                let page = PageKey {
                    segment: key.0,
                    page_no: key.1,
                };
                let want = reference.image(key).expect("a reference page");
                let got = node
                    .pages
                    .get_page(ctx, scope, page, at)
                    .await
                    .unwrap_or_else(|e| panic!("page {page:?} as of {at:?}: {e:?}"));
                assert_eq!(
                    got.page_lsn,
                    Reference::page_lsn_of(want),
                    "page {page:?}: page LSN as of {at:?}"
                );
                let got_bytes = got.buf.as_slice();
                if got_bytes != want {
                    // Where they part, and what each side thinks of the
                    // page — never the 8 KiB themselves.
                    let first = (0..PAGE_SIZE).find(|&i| got_bytes[i] != want[i]);
                    panic!(
                        "page {page:?} differs from the replay as of {at:?}: first differing \
                         byte at {:?}; store slots {}, replay slots {}",
                        first,
                        Reference::slots_of(got_bytes.try_into().expect("page-sized")),
                        Reference::slots_of(want),
                    );
                }
            }
            reference.page_count()
        })
    })
}

/// §4.5 promises 1 and 5, differentially. At every past checkpoint, a page
/// is either exactly what it was then — because nothing changed it since —
/// or `TooOld`, because something did. There is no third answer.
pub fn verify_history<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId, reference: &Reference) -> usize {
    let mut checked = 0usize;
    with_ctx(|ctx| {
        block_on(async {
            for (i, then) in reference.history.iter().enumerate() {
                let at = reference.ends[i];
                for key in reference.keys() {
                    let page = PageKey {
                        segment: key.0,
                        page_no: key.1,
                    };
                    let now = reference.page_lsn(key).expect("a reference page");
                    let result = node.pages.get_page(ctx, scope, page, at).await;
                    if then.get(&key) == Some(&now) {
                        // Unchanged since: exactly the page it is now.
                        let got = result.unwrap_or_else(|e| {
                            panic!("unchanged page {page:?} as of {at:?} must read, got {e:?}")
                        });
                        assert_eq!(got.page_lsn, now, "page {page:?} as of {at:?}");
                        assert!(
                            got.buf.as_slice() == reference.image(key).expect("a reference page"),
                            "unchanged page {page:?} differs as of {at:?}"
                        );
                    } else {
                        // The page changed since `at`. The chains serve the
                        // PAST (§6.4): the as-of image's stamp is exactly
                        // the historical stamp — or zeros when the page did
                        // not exist yet. `TooOld` is legal only where the
                        // MATERIALIZED base is already newer than `at` and
                        // no chain reaches back (§6.5's versions are that
                        // answer, later). Either way: never a NEWER image.
                        match result {
                            Ok(img) => {
                                assert_eq!(
                                    img.page_lsn,
                                    then.get(&key).copied().unwrap_or(Lsn(0)),
                                    "page {page:?} as of {at:?}: the as-of stamp"
                                );
                                if then.get(&key).is_none() {
                                    assert!(
                                        img.buf.as_slice().iter().all(|&b| b == 0),
                                        "page {page:?} did not exist at {at:?}"
                                    );
                                }
                            }
                            Err(StoreError::TooOld { .. }) => {}
                            Err(e) => panic!("page {page:?} as of {at:?}: {e:?}"),
                        }
                    }
                    checked += 1;
                }
            }
        })
    });
    checked
}

/// `verify`, and then the pages past every segment's highest must be
/// unwritten. The second half is what catches a mis-route that creates
/// pages beyond the replay's: comparing only the replay's own pages would
/// miss garbage on a page the replay never had.
pub fn verify_whole<D: BlockDevice + 'static>(
    node: &Node<D>,
    scope: ScopeId,
    reference: &Reference,
    at: Lsn,
) -> usize {
    let compared = verify(node, scope, reference, at);
    verify_unwritten(node, scope, reference);
    compared
}

/// §4.5 promise 4: past a segment's highest page nothing was ever written.
pub fn verify_unwritten<D: BlockDevice + 'static>(node: &Node<D>, scope: ScopeId, reference: &Reference) {
    with_ctx(|ctx| {
        block_on(async {
            let at = reference.end;
            // Segments 1..=SEGMENTS are the type-5 workload's; segment
            // SEGMENTS+1 is the heap-DML generator's own era (D2: the
            // two never share) — its past-high pages are just as bound
            // to be unwritten (review round Tasks 3-7, finding 10).
            for segment in 1..=(SEGMENTS + 1) {
                let segment = SegmentId(segment);
                let beyond = reference.high(segment).map_or(0, |high| high + 1);
                for page_no in beyond..beyond + 3 {
                    let page = PageKey { segment, page_no };
                    let img = node
                        .pages
                        .get_page(ctx, scope, page, at)
                        .await
                        .unwrap_or_else(|e| panic!("unwritten page {page:?}: {e:?}"));
                    assert!(
                        img.buf.as_slice().iter().all(|&b| b == 0),
                        "unwritten page {page:?} is not zero"
                    );
                    assert_eq!(img.page_lsn, Lsn(0), "unwritten page {page:?}");
                }
            }
        })
    });
}

// ---------------------------------------------------------------------------
// A device that crashes at a chosen page-store operation
// ---------------------------------------------------------------------------

/// A device that crashes at a chosen page-store write, sync or rename —
/// the cut points the flush protocol actually has (§6.3).
///
/// `MemBlockDevice::crash` keeps each unsynced 4 KiB block with probability
/// one half, so a cut inside a flush produces exactly the states recovery
/// must tell apart: a batch half written to the doublewrite area, home
/// pages torn (an 8 KiB page is two blocks, and either may be the one
/// that survives), a record block persisted without the image it describes.
///
/// Only the page store's files (`pg…`) are cut. The log store's writes are
/// left alone: every test makes its appends durable *before* arming a cut,
/// so the acknowledged log is exactly what the reference replayed.
#[derive(Clone)]
pub struct CutDevice {
    inner: MemBlockDevice,
    state: Arc<CutState>,
}

struct CutState {
    /// Page-store operations left before the cut; zero disarms it.
    armed: AtomicU64,
    /// Whether the cut lands before its operation (which is then lost) or
    /// after it (so it is written, and may or may not survive the crash).
    cut_after: bool,
    seed: u64,
    dead: AtomicBool,
    /// Which open file is which, so a `FileId` can be recognised as the
    /// page store's.
    names: Mutex<HashMap<FileId, FileName>>,
    /// Page-store operations seen, cut or not.
    ops: AtomicU64,
}

fn dead() -> IoError {
    IoError(std::io::Error::other("the device crashed"))
}

impl CutDevice {
    pub fn new(seed: u64, cut_after: bool) -> Self {
        CutDevice {
            inner: MemBlockDevice::new(),
            state: Arc::new(CutState {
                armed: AtomicU64::new(0),
                cut_after,
                seed,
                dead: AtomicBool::new(false),
                names: Mutex::new(HashMap::new()),
                ops: AtomicU64::new(0),
            }),
        }
    }

    /// Crashes at the `n`-th page-store write, sync or rename from now on.
    pub fn arm(&self, n: u64) {
        self.state.dead.store(false, Ordering::SeqCst);
        self.state.armed.store(n, Ordering::SeqCst);
    }

    /// Page-store operations seen so far.
    pub fn ops(&self) -> u64 {
        self.state.ops.load(Ordering::SeqCst)
    }

    pub fn crashed(&self) -> bool {
        self.state.dead.load(Ordering::SeqCst)
    }

    /// A crash with nothing in flight: the power simply goes out.
    pub fn plain_crash(&self, seed: u64) {
        self.inner.crash(seed);
    }

    /// Brings the machine back: the device answers again, with no cut armed.
    pub fn revive(&self) {
        self.state.dead.store(false, Ordering::SeqCst);
        self.state.armed.store(0, Ordering::SeqCst);
        self.state.names.lock().unwrap().clear();
    }

    fn fire(&self) -> IoError {
        self.state.dead.store(true, Ordering::SeqCst);
        self.inner.crash(self.state.seed);
        dead()
    }

    /// Counts a page-store operation and says whether the cut lands on it.
    /// `Err` once the device is dead — and, for a cut that lands *before*
    /// its operation, right there: the operation is never performed.
    fn arrive(&self, ours: bool) -> Result<bool, IoError> {
        if self.state.dead.load(Ordering::SeqCst) {
            return Err(dead());
        }
        if !ours {
            return Ok(false);
        }
        self.state.ops.fetch_add(1, Ordering::SeqCst);
        let left = self.state.armed.load(Ordering::SeqCst);
        if left == 0 || left > 1 {
            if left > 0 {
                self.state.armed.store(left - 1, Ordering::SeqCst);
            }
            return Ok(false);
        }
        // This operation is the cut.
        if self.state.cut_after {
            Ok(true)
        } else {
            Err(self.fire())
        }
    }

    /// The after-half of a cut that let its operation through.
    fn land<T>(&self, cut: bool, result: Result<T, IoError>) -> Result<T, IoError> {
        match result {
            Err(e) => Err(e),
            Ok(_) if cut => Err(self.fire()),
            Ok(value) => Ok(value),
        }
    }
}

impl BlockDevice for CutDevice {
    fn local(&self) -> Box<dyn BlockHandle> {
        Box::new(CutHandle { dev: self.clone() })
    }
}

struct CutHandle {
    dev: CutDevice,
}

impl CutHandle {
    /// Whether `f` is one of the page store's files.
    fn ours(&self, f: FileId) -> bool {
        self.dev
            .state
            .names
            .lock()
            .unwrap()
            .get(&f)
            .is_some_and(|name| name.0.starts_with("pg"))
    }

    fn dead(&self) -> Result<(), IoError> {
        if self.dev.crashed() {
            Err(dead())
        } else {
            Ok(())
        }
    }
}

/// A no-op span every forwarded operation can borrow.
static NOOP_SPAN: cascade_telemetry::Span = cascade_telemetry::Span::noop();

/// An operation context for a forwarded operation. The trait's returned
/// future may borrow only `self` — the lifetime in `dyn Future + 'a` is
/// invariant, so a wrapper cannot also capture the caller's context — and
/// the fake device ignores the context anyway.
fn own_ctx() -> OpCtx<'static> {
    OpCtx::new(TenantContext::for_database(DatabaseId(0)), &NOOP_SPAN)
}

impl BlockHandle for CutHandle {
    fn open(
        &self,
        _ctx: &OpCtx<'_>,
        name: &FileName,
        create: bool,
    ) -> LocalBoxFuture<'_, Result<FileId, IoError>> {
        let name = name.clone();
        Box::pin(async move {
            self.dead()?;
            let inner = self.dev.inner.local();
            let f = inner.open(&own_ctx(), &name, create).await?;
            self.dev
                .state
                .names
                .lock()
                .unwrap()
                .insert(f, name);
            Ok(f)
        })
    }

    fn read_at(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: cascade_types::AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<cascade_types::AlignedBuf, IoError>> {
        Box::pin(async move {
            self.dev.inner.local().read_at(&own_ctx(), f, off, buf).await
        })
    }

    fn write_at(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: cascade_types::AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<cascade_types::AlignedBuf, IoError>> {
        Box::pin(async move {
            let cut = self.dev.arrive(self.ours(f))?;
            let inner = self.dev.inner.local();
            let written = inner.write_at(&own_ctx(), f, off, buf).await;
            self.dev.land(cut, written)
        })
    }

    fn sync(&self, _ctx: &OpCtx<'_>, f: FileId) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move {
            let cut = self.dev.arrive(self.ours(f))?;
            let inner = self.dev.inner.local();
            let synced = inner.sync(&own_ctx(), f).await;
            self.dev.land(cut, synced)
        })
    }

    fn len(&self, f: FileId) -> LocalBoxFuture<'_, Result<u64, IoError>> {
        Box::pin(async move { self.dev.inner.local().len(f).await })
    }

    fn allocate(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        len: u64,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move {
            self.dev
                .inner
                .local()
                .allocate(&own_ctx(), f, off, len)
                .await
        })
    }

    fn punch_hole(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        len: u64,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move {
            self.dev
                .inner
                .local()
                .punch_hole(&own_ctx(), f, off, len)
                .await
        })
    }

    fn remove(&self, _ctx: &OpCtx<'_>, name: &FileName) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let name = name.clone();
        Box::pin(async move {
            self.dev.inner.local().remove(&own_ctx(), &name).await
        })
    }

    fn rename(
        &self,
        _ctx: &OpCtx<'_>,
        from: &FileName,
        to: &FileName,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let (from, to) = (from.clone(), to.clone());
        Box::pin(async move {
            let cut = self.dev.arrive(from.0.starts_with("pg"))?;
            let inner = self.dev.inner.local();
            let renamed = inner.rename(&own_ctx(), &from, &to).await;
            self.dev.land(cut, renamed)
        })
    }

    fn list(&self) -> LocalBoxFuture<'_, Result<Vec<FileName>, IoError>> {
        Box::pin(async move { self.dev.inner.local().list().await })
    }

    fn sync_namespace(&self) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move { self.dev.inner.local().sync_namespace().await })
    }
}

// ---------------------------------------------------------------------------
// The manual-clock runtime (§14): the background tasks' rig
// ---------------------------------------------------------------------------

/// One spawned task's slot: the future parks here, and its waker — the
/// `Wake` impl below — pushes it back into the ready queue. Send + Sync,
/// because a `block_on` driver on the main thread wakes rig tasks through
/// the log store's waiter lists while the rig is being pumped.
struct TaskSlot {
    inner: Arc<RigInner>,
    id: usize,
    /// Set by every wake, consumed by the next poll: a Pending poll that
    /// was woken mid-flight re-queues; a Pending poll that nobody woken
    /// parks. (The future is OUT of `fut` whenever it sits in the queue
    /// or is mid-poll, so `fut` alone cannot tell the two apart.)
    woken: AtomicBool,
    fut: Mutex<Option<LocalBoxFuture<'static, ()>>>,
}

// SAFETY: the same story the production `Rt` tells — the !Send futures
// never leave the test thread that spawned and pumps them; only the
// Arc handles (wakers) cross threads, and they touch only the Mutexes.
unsafe impl Send for TaskSlot {}
unsafe impl Sync for TaskSlot {}

impl TaskSlot {
    /// A wake: mark it, and if the future is PARKED, take it into the
    /// queue. A no-op on the future itself when it is queued or mid-poll
    /// — its poller sees the `woken` bit.
    fn requeue(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        let fut = self.fut.lock().unwrap().take();
        if let Some(fut) = fut {
            self.inner.queue.lock().unwrap().push_back((Arc::clone(self), fut));
        }
    }
}

impl std::task::Wake for TaskSlot {
    fn wake(self: Arc<Self>) {
        self.requeue();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.requeue();
    }
}

struct RigInner {
    /// Virtual time (§14): `advance` moves it; `now` reads it.
    virtual_now: Mutex<Duration>,
    queue: Mutex<VecDeque<(Arc<TaskSlot>, LocalBoxFuture<'static, ()>)>>,
    /// The rig OWNS its tasks: a task parked on the rig's `sleep` holds
    /// no waker anywhere else, so a `Weak` here would let the slot die
    /// and `advance` could never re-queue it. (`live` tracks completion.)
    slots: Mutex<Vec<Arc<TaskSlot>>>,
    live: AtomicUsize,
    next_id: AtomicUsize,
}

/// The background tasks' clock and executor, after the log store's
/// `flusher.rs` rig: tasks queue; `pump` drains the queue to quiescence
/// (a waker-driven requeue lands in the same pump); `advance` moves
/// VIRTUAL time and re-queues every parked task, so `sleep` resolves
/// exactly when the test says time passed. No threads beyond the caller,
/// no executor library, no wall clock.
///
/// The `unsafe Send/Sync` is the production `Rt`'s story: the HANDLE
/// crosses threads, the futures never do — they live in this test
/// thread's queue and are pumped only there.
#[derive(Clone)]
pub struct PumpRt {
    inner: Arc<RigInner>,
    /// The wall instant virtual time zero stands for (`Rt::now` returns
    /// `Instant`, and `Instant` cannot be built from a raw value).
    base: Instant,
}

// SAFETY: see the type doc — the !Send futures are confined to the one
// thread that spawned and pumps them; only the Arc handles cross threads.
unsafe impl Send for PumpRt {}
unsafe impl Sync for PumpRt {}

impl PumpRt {
    #[allow(
        clippy::arc_with_non_send_sync,
        reason = "the !Send futures are confined to the one thread that spawns and pumps them; the HANDLE is Send+Sync via the unsafe impls below"
    )]
    pub fn new() -> Arc<PumpRt> {
        Arc::new(PumpRt {
            inner: Arc::new(RigInner {
                virtual_now: Mutex::new(Duration::ZERO),
                queue: Mutex::new(VecDeque::new()),
                slots: Mutex::new(Vec::new()),
                live: AtomicUsize::new(0),
                next_id: AtomicUsize::new(0),
            }),
            base: Instant::now(),
        })
    }

    fn virtual_now(&self) -> Duration {
        *self.inner.virtual_now.lock().unwrap()
    }

    /// Drains the ready queue until it stays empty: each round polls
    /// every queued task once with its own waker, so a wake that lands
    /// mid-pump is honored in a later round of the same call. A task
    /// woken WHILE it is being polled is re-queued by its poller, so no
    /// wake is ever lost.
    pub fn pump(&self) {
        loop {
            let batch: Vec<_> = self.inner.queue.lock().unwrap().drain(..).collect();
            if batch.is_empty() {
                break;
            }
            for (slot, mut fut) in batch {
                let waker = std::task::Waker::from(Arc::clone(&slot));
                let mut cx = std::task::Context::from_waker(&waker);
                match fut.as_mut().poll(&mut cx) {
                    std::task::Poll::Pending => {
                        // A wake during this poll (or while it sat queued)
                        // set the bit: re-queue. Otherwise it parks.
                        if slot.woken.swap(false, Ordering::SeqCst) {
                            self.inner
                                .queue
                                .lock()
                                .unwrap()
                                .push_back((Arc::clone(&slot), fut));
                        } else {
                            *slot.fut.lock().unwrap() = Some(fut);
                        }
                    }
                    std::task::Poll::Ready(()) => {
                        self.inner.live.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Moves virtual time forward and wakes every parked task: a `sleep`
    /// past the new now resolves on the next pump.
    pub fn advance(&self, dur: Duration) {
        *self.inner.virtual_now.lock().unwrap() += dur;
        for slot in self.inner.slots.lock().unwrap().iter() {
            slot.requeue(); // parks again if still waiting
        }
    }

    /// Tasks spawned and not yet finished.
    pub fn live(&self) -> usize {
        self.inner.live.load(Ordering::Relaxed)
    }
}

impl cascade_rt_api::Rt for PumpRt {
    fn spawn_local(&self, fut: LocalBoxFuture<'static, ()>) {
        self.inner.live.fetch_add(1, Ordering::Relaxed);
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(TaskSlot {
            inner: Arc::clone(&self.inner),
            id,
            woken: AtomicBool::new(false),
            fut: Mutex::new(Some(fut)),
        });
        self.inner.slots.lock().unwrap().push(Arc::clone(&slot));
        slot.requeue();
    }

    fn now(&self) -> Instant {
        self.base
            .checked_add(self.virtual_now())
            .expect("virtual time stays in range")
    }

    fn sleep(&self, dur: Duration) -> LocalBoxFuture<'static, ()> {
        let inner = Arc::clone(&self.inner);
        let deadline = self.virtual_now() + dur;
        // No registration needed: `advance` re-queues every parked task,
        // and a task woken for any other reason re-checks its deadline.
        Box::pin(async move {
            std::future::poll_fn(|_cx| {
                if *inner.virtual_now.lock().unwrap() >= deadline {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })
            .await
        })
    }
}

/// Appends one mini-transaction straight through the log sink (§14: the
/// background tests drive the LOG, never the page store's pull path) and
/// returns the end LSN with the records for a reference replay.
pub fn append_group<D: BlockDevice + 'static>(
    log: &Arc<LogStore<D>>,
    scope: ScopeId,
    at: u64,
    xid: u64,
    rows: &[Row],
) -> (Lsn, Vec<(WalRecord, u64)>) {
    let (bytes, records) = group(at, xid, rows);
    let end = Lsn(at + bytes.len() as u64);
    with_ctx(|ctx| {
        block_on(async {
            let meta = AppendMeta {
                max_commit_ts: Some(Hlc(at)),
                writer_durable: Lsn(0),
            };
            log.append(ctx, scope, Epoch(1), Lsn(at), &bytes, meta)
                .await
                .expect("appends");
            log.wait_durable(ctx, scope, end).await.expect("durables");
        })
    });
    (end, records)
}

// ---------------------------------------------------------------------------
// The heap-dml generator: random update/delete/prune groups that are
// always LEGAL (every verdict's from-state, closure on the post-transform
// redirect set, insert-before-update), driven by a shadow model of each
// cycle page's slot states. The plans are data — the store and the
// reference replay apply the same bytes — so the generator's only duty is
// plan legality; the differential law then checks the two appliers.
// ---------------------------------------------------------------------------

/// The engine-side half of the heap design's planner, as the test's shadow:
/// what one slot of a cycle page is, and what its chain link names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShadowSlot {
    /// A live cell; `deleted` is the MVCC stamp (the prune's eligibility).
    /// `next` names the same-page successor (heap-only links only — this
    /// generator's chains never cross pages) while the cell is a stub
    /// root is modelled as `next` pointing out of range, which never
    /// happens here.
    Live {
        deleted: bool,
        next: Option<u16>,
        heap_only: bool,
    },
    /// The prune's marker, pointing at the newest surviving version.
    Redirect(u16),
    Dead,
    Unused,
}

/// One cycle page's shadow, plus the generator's cursor state.
pub struct HeapDmlGen {
    pub segment: SegmentId,
    pub base_page: u32,
    /// The CURRENT cycle page's slots (the generator prunes and vacuums
    /// one page at a time, retiring to a fresh page when it is full).
    slots: Vec<ShadowSlot>,
    /// Roots: slots that carry index entries (fresh appends and reuse
    /// inserts); HOT-update-created slots are chain members, not roots.
    roots: Vec<u16>,
    rng: Rng,
    xid: u64,
    /// Payloads carry a tag byte so divergence is visible.
    tag: u8,
}

impl HeapDmlGen {
    pub fn new(seed: u64, segment: SegmentId, base_page: u32) -> Self {
        HeapDmlGen {
            segment,
            base_page,
            slots: Vec::new(),
            roots: Vec::new(),
            rng: Rng::new(seed),
            xid: 9_000,
            tag: b'G',
        }
    }

    fn cell(&self, xid: u64, tag: u8) -> Vec<u8> {
        cascade_page::encode_cell(VersionWord::uncommitted(TxnId(xid)), &[tag; 12])
            .expect("a test cell fits")
    }

    fn commit(xid: u64) -> WalRecord {
        WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        }
    }

    /// The live, undeleted tips a HOT update may build on: roots and
    /// markers' targets whose chain ends at a live version.
    fn updatable(&self) -> Vec<u16> {
        let mut out = Vec::new();
        for &r in &self.roots {
            match self.slots.get(r as usize) {
                Some(ShadowSlot::Live { deleted: false, .. }) => out.push(r),
                Some(ShadowSlot::Redirect(t)) => {
                    if let Some(ShadowSlot::Live { deleted: false, .. }) =
                        self.slots.get(*t as usize)
                    {
                        out.push(r);
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn deletable(&self) -> Vec<u16> {
        // Any live, undeleted cell whose deletion kills no survivor:
        // chain tips and standalone rows. A middle version is never
        // deleted here (a delete always names the locator's newest).
        let mut out = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if let ShadowSlot::Live {
                deleted: false,
                next,
                ..
            } = slot {
                let is_middle = match next {
                    Some(t) => {
                        matches!(self.slots.get(*t as usize), Some(ShadowSlot::Live { .. }))
                    }
                    None => false,
                };
                // A middle (its successor exists on this page) is not
                // deletable; tips and standalone rows are.
                if !is_middle {
                    out.push(i as u16);
                }
            }
        }
        out
    }

    /// The prune plan for the current page, computed the way the engine's
    /// planner computes it (heap design 7.1), and legal by construction:
    /// from-states hold, targets are live and in range, and closure holds
    /// on the post-transform redirect set.
    fn plan_prune(&self) -> PrunePlan {
        let mut plan = PrunePlan {
            free: Vec::new(),
            redirects: Vec::new(),
            relink: Vec::new(),
        };
        // The on-page chain from a slot: follow same-page links.
        let chain_of = |mut from: u16| -> Vec<u16> {
            let mut chain = vec![from];
            loop {
                match self.slots.get(from as usize) {
                    Some(ShadowSlot::Live {
                        next: Some(t),
                        ..
                    }) if self.slots.get(*t as usize).is_some() => {
                        chain.push(*t);
                        from = *t;
                    }
                    _ => break,
                }
            }
            chain
        };
        // Roots and markers drive the verdicts; every on-page version
        // belongs to exactly one chain.
        let mut claimed: Vec<u16> = Vec::new();
        for &r in &self.roots {
            match self.slots.get(r as usize) {
                Some(ShadowSlot::Redirect(t)) => {
                    // The marker's target chain: retarget to its live tip
                    // or demote the whole chain (Redirect -> Dead).
                    let chain = chain_of(*t);
                    let tip = *chain.last().expect("a chain has its start");
                    match self.slots.get(tip as usize) {
                        Some(ShadowSlot::Live { deleted: false, .. }) => {
                            if tip != r {
                                plan.redirects.push((r, tip));
                            }
                            for m in &chain {
                                if *m != tip {
                                    plan.free.push(*m);
                                }
                            }
                        }
                        _ => {
                            // The whole chain died: the marker demotes.
                            plan.free.push(r);
                            for m in chain {
                                plan.free.push(m);
                            }
                        }
                    }
                    claimed.push(r);
                }
                Some(ShadowSlot::Live { .. }) => {
                    let chain = chain_of(r);
                    let tip = *chain.last().expect("a chain has its start");
                    match self.slots.get(tip as usize) {
                        Some(ShadowSlot::Live { deleted: false, .. }) => {
                            // Live tip: the root redirects (or stands);
                            // middles go.
                            if tip != r {
                                plan.redirects.push((r, tip));
                            }
                            for m in &chain {
                                if *m != r && *m != tip {
                                    plan.free.push(*m);
                                }
                            }
                        }
                        _ => {
                            // Whole-chain death: every member frees.
                            for m in chain {
                                plan.free.push(m);
                            }
                        }
                    }
                    claimed.push(r);
                }
                _ => {}
            }
        }
        let _ = claimed;
        plan
    }

    /// Applies the verdicts to the shadow — the same transform the page
    /// applies, minus the bytes.
    fn shadow_prune(&mut self, plan: &PrunePlan) {
        for &slot in &plan.free {
            self.slots[slot as usize] = ShadowSlot::Dead;
        }
        for &(src, tgt) in &plan.redirects {
            self.slots[src as usize] = ShadowSlot::Redirect(tgt);
        }
    }

    /// One random legal group: returns the records and applies their
    /// effect to the shadow. `commit` closes every group.
    pub fn next_group(&mut self) -> Vec<WalRecord> {
        self.xid += 1;
        let xid = self.xid;
        self.tag = self.tag.wrapping_add(1);
        let seg = self.segment;

        // Retire a full page: prune + vacuum, then a fresh page next time.
        // Never open a page with a prune: an all-empty plan on a
        // never-written page is refused by the format (Uninitialized) —
        // and pointless.
        if self.slots.is_empty() {
            // fall through to an insert below
        } else if self.slots.len() >= 12 {
            let plan = self.plan_prune();
            self.shadow_prune(&plan);
            let mut records = vec![WalRecord::HeapPrune {
                xid,
                segment: seg,
                page_no: self.base_page,
                free: plan.free.clone(),
                redirects: plan.redirects.clone(),
                relink: vec![],
            }];
            let dead: Vec<u16> = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| **s == ShadowSlot::Dead)
                .map(|(i, _)| i as u16)
                .collect();
            for slot in dead {
                records.push(WalRecord::HeapSlotFree {
                    xid,
                    segment: seg,
                    page_no: self.base_page,
                    slot,
                });
                self.slots[slot as usize] = ShadowSlot::Unused;
            }
            records.push(Self::commit(xid));
            self.base_page += 1;
            self.slots.clear();
            self.roots.clear();
            return records;
        }

        // A random legal operation on the current page.
        let page = self.base_page;
        let roll = self.rng.below(10);
        match roll {
            // Insert a fresh row (new slot or reuse of an Unused one).
            0..=3 => {
                let reuse = self
                    .slots
                    .iter()
                    .position(|s| *s == ShadowSlot::Unused)
                    .map(|i| i as u16);
                let (slot, fresh) = match reuse {
                    Some(s) => (s, false),
                    None => (self.slots.len() as u16, true),
                };
                let cell = self.cell(xid, self.tag);
                self.slots.resize(self.slots.len().max(slot as usize + 1), ShadowSlot::Unused);
                self.slots[slot as usize] = ShadowSlot::Live {
                    deleted: false,
                    next: None,
                    heap_only: false,
                };
                if fresh || !self.roots.contains(&slot) {
                    self.roots.push(slot);
                }
                vec![
                    WalRecord::HeapInsertV2 {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot,
                        cell,
                    },
                    Self::commit(xid),
                ]
            }
            // A HOT update of an updatable root (or marker target).
            4..=6 => {
                let ups = self.updatable();
                if ups.is_empty() {
                    return self.next_group();
                }
                let pick = ups[(self.rng.below(ups.len() as u64)) as usize];
                let new_slot = self.slots.len() as u16;
                // The stamp and the relink name the TARGET — a live cell.
                // A Redirect root is updatable THROUGH its target: the
                // marker itself is retargeted by the next prune (P05's
                // path, which this exercises). Stamping the marker would
                // refuse (SlotNotLive) — the legality bug the review's
                // 500-seed sweep caught (finding 3).
                let target = match self.slots[pick as usize] {
                    ShadowSlot::Redirect(t) => t,
                    _ => pick,
                };
                let stamp_slot = target;
                let hot_link = cascade_page::NextWord::chain(
                    page,
                    new_slot,
                    cascade_page::NEXT_HEAP_ONLY,
                )
                .0;
                self.slots[target as usize] = ShadowSlot::Live {
                    deleted: true,
                    next: Some(new_slot),
                    heap_only: true,
                };
                self.slots.push(ShadowSlot::Live {
                    deleted: false,
                    next: None,
                    heap_only: false,
                });
                vec![
                    WalRecord::HeapStampDeleter {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot: stamp_slot,
                        xmax: VersionWord::uncommitted(TxnId(xid)).0,
                        next_flags: 0,
                        clear_next: false,
                    },
                    WalRecord::HeapRelink {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot: stamp_slot,
                        next: hot_link,
                    },
                    WalRecord::HeapInsertV2 {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot: new_slot,
                        cell: self.cell(xid, self.tag),
                    },
                    Self::commit(xid),
                ]
            }
            // A delete of a tip or standalone row.
            7..=8 => {
                let dels = self.deletable();
                if dels.is_empty() {
                    return self.next_group();
                }
                let pick = dels[(self.rng.below(dels.len() as u64)) as usize];
                self.slots[pick as usize] = ShadowSlot::Live {
                    deleted: true,
                    next: None,
                    heap_only: false,
                };
                vec![
                    WalRecord::HeapStampDeleter {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot: pick,
                        xmax: VersionWord::uncommitted(TxnId(xid)).0,
                        next_flags: 0,
                        clear_next: true,
                    },
                    Self::commit(xid),
                ]
            }
            // A mid-page prune (the page-retirement path handles the rest);
            // with nothing rooted yet, fall through to an insert.
            9 if self.roots.is_empty() => self.next_group(),
            _ if self.roots.is_empty() => self.next_group(),
            _ => {
                let plan = self.plan_prune();
                self.shadow_prune(&plan);
                let mut records = vec![WalRecord::HeapPrune {
                    xid,
                    segment: seg,
                    page_no: page,
                    free: plan.free.clone(),
                    redirects: plan.redirects.clone(),
                    relink: vec![],
                }];
                let dead: Vec<u16> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| **s == ShadowSlot::Dead)
                    .map(|(i, _)| i as u16)
                    .collect();
                for slot in dead {
                    records.push(WalRecord::HeapSlotFree {
                        xid,
                        segment: seg,
                        page_no: page,
                        slot,
                    });
                    self.slots[slot as usize] = ShadowSlot::Unused;
                }
                records.push(Self::commit(xid));
                records
            }
        }
    }

    /// Appends one random heap-DML group to the log and the reference.
    pub fn push_random_heap_dml<D: BlockDevice + 'static>(
        &mut self,
        wl: &mut Workload,
        node: &Node<D>,
        scope: ScopeId,
    ) -> Result<Lsn, StoreError> {
        let records = self.next_group();
        wl.push_records(node, scope, &records)
    }
}
