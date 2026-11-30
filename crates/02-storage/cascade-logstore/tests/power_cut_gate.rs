//! The power-cut gate (T5.7's runnable half): the whole log store —
//! frames, manifest, the §5.7 recovery scan — on a REAL O_DIRECT device
//! (`GlommioBlockDevice` over a real directory), through a cut that
//! models the one failure software usually cannot exercise: **acked
//! writes silently lost**. A disk whose write-back cache reports
//! completion and then loses the block on power loss acks a write the
//! hardware does not keep; `PowerCutDevice` is exactly that layer over
//! real `O_DIRECT` files — post-cut writes and syncs return `Ok` and
//! reach nothing, reads pass through to the device (the stale truth) —
//! so the gate runs wherever a real directory exists, no root, no
//! device-mapper.
//!
//! What this gate CANNOT model is a disk that lies about `fsync` itself
//! (the cache loses blocks it reported durable) — that stays the
//! bare-metal lab's job. What it proves here: the recovery scan treats
//! the silent-loss tail as a torn flush (§5.7), the acknowledged prefix
//! replays byte-identical through a real reopen, and the store resumes
//! writing at the true end without error.
//!
//! Awaits inline inside the executor, never `block_on` within it (the
//! page store's real-device test's lesson: a nested `block_on` parks the
//! thread and the `DmaFile` completions never arrive).

use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use cascade_blockdev::GlommioBlockDevice;
use cascade_logstore::{Config, LogStore};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::types::AppendMeta;
use cascade_storage_api::{
    BlockDevice, BlockHandle, FileId, FileName, IoError, KeyRef, OpCtx, TenantContext,
};
use cascade_types::{AlignedBuf, DatabaseId, Epoch, Hlc, Lsn, LocalBoxFuture, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };

/// The lying-cache layer over a real device: pre-cut I/O forwards
/// honestly; post-cut writes and syncs ACK and vanish; reads always see
/// the device's truth.
struct PowerCutDevice {
    inner: Arc<GlommioBlockDevice>,
    cut: Arc<AtomicBool>,
}

impl PowerCutDevice {
    fn new(root: PathBuf) -> (Arc<Self>, Arc<AtomicBool>) {
        let cut = Arc::new(AtomicBool::new(false));
        let dev = Arc::new(PowerCutDevice {
            inner: Arc::new(GlommioBlockDevice::new(root)),
            cut: Arc::clone(&cut),
        });
        (dev, cut)
    }
}

impl BlockDevice for PowerCutDevice {
    fn local(&self) -> Box<dyn BlockHandle> {
        Box::new(CutHandle {
            inner: self.inner.local(),
            cut: Arc::clone(&self.cut),
        })
    }
}

struct CutHandle {
    inner: Box<dyn BlockHandle>,
    cut: Arc<AtomicBool>,
}

impl CutHandle {
    fn lying(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }
}

impl BlockHandle for CutHandle {
    fn open(
        &self,
        ctx: &OpCtx<'_>,
        name: &FileName,
        create: bool,
    ) -> LocalBoxFuture<'_, Result<FileId, IoError>> {
        self.inner.open(ctx, name, create)
    }

    fn read_at(
        &self,
        ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        // Reads pass through: the device holds the truth (pre-cut bytes),
        // and the lie lives only on the write side.
        self.inner.read_at(ctx, f, off, buf)
    }

    fn write_at(
        &self,
        ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        if self.lying() {
            // ACK the write; forward nothing. The bytes exist only in the
            // dying process's memory — exactly a write-back cache block
            // that power loss will take. (Mutation check: forwarding the
            // write fails the gate at "the acknowledged prefix is the
            // recovery point" — the gate exercises real persistence.)
            return Box::pin(async move { Ok(buf) });
        }
        self.inner.write_at(ctx, f, off, buf)
    }

    fn sync(&self, _ctx: &OpCtx<'_>, _f: FileId) -> LocalBoxFuture<'_, Result<(), IoError>> {
        // The lie: durability reported for bytes that were dropped.
        Box::pin(async move { Ok(()) })
    }

    fn len(&self, f: FileId) -> LocalBoxFuture<'_, Result<u64, IoError>> {
        self.inner.len(f)
    }

    fn allocate(
        &self,
        ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        len: u64,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        if self.lying() {
            return Box::pin(async move { Ok(()) });
        }
        self.inner.allocate(ctx, f, off, len)
    }

    fn punch_hole(
        &self,
        ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        len: u64,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.punch_hole(ctx, f, off, len)
    }

    fn remove(
        &self,
        ctx: &OpCtx<'_>,
        name: &FileName,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.remove(ctx, name)
    }

    fn rename(
        &self,
        ctx: &OpCtx<'_>,
        from: &FileName,
        to: &FileName,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.rename(ctx, from, to)
    }

    fn list(&self) -> LocalBoxFuture<'_, Result<Vec<FileName>, IoError>> {
        self.inner.list()
    }

    fn sync_namespace(&self) -> LocalBoxFuture<'_, Result<(), IoError>> {
        // Names created before the cut forwarded honestly; nothing
        // post-cut needs persisting — the ack lies either way.
        Box::pin(async move { Ok(()) })
    }
}

fn group_bytes(xid: u64, body: &[u8], at: u64) -> Vec<u8> {
    let ins = encode(
        &WalRecord::HeapInsert {
            xid,
            segment: SegmentId(1),
            cell: body.to_vec(),
        },
        Lsn(at),
        1,
    );
    let com = encode_with_flags(
        &WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        },
        Lsn(at + ins.len() as u64),
        1,
        FLAG_GROUP_END,
    );
    let mut b = ins;
    b.extend(com);
    b
}

fn meta(ts: u64) -> AppendMeta {
    AppendMeta {
        max_commit_ts: Some(Hlc(ts)),
        writer_durable: Lsn(0),
    }
}

#[test]
fn a_cut_loses_exactly_the_unpersisted_and_the_prefix_replays() {
    let dir = std::env::temp_dir().join(format!(
        "cascade-logstore-power-cut-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");

    let dir_cleanup = dir.clone();
    let ex = glommio::LocalExecutorBuilder::new(glommio::Placement::Unbound)
        .name("power-cut-gate")
        .make()
        .expect("executor builds");
    ex.run(async move {
        let span = cascade_telemetry::Span::noop();
        let ctx = OpCtx::new(TenantContext::for_database(DatabaseId(0)), &span);

        // Phase 1 — honest device: six groups, each acked and verified.
        let (dev, cut) = PowerCutDevice::new(dir.clone());
        let store = LogStore::open_with(
            dev.clone(),
            Config { cache_cap: 1 << 20, segment_size: 1 << 20 },
        )
        .await
        .expect("opens");
        store.create_scope(&ctx, SCOPE, Epoch(1), KEY).await.expect("scope");

        let mut phase1_end = Lsn(0);
        let mut phase1 = Vec::new();
        for i in 1..=6u64 {
            let g = group_bytes(i, &[0xC0 + i as u8; 64], phase1_end.0);
            store
                .append(&ctx, SCOPE, Epoch(1), phase1_end, &g, meta(i))
                .await
                .expect("appends");
            let end = Lsn(phase1_end.0 + g.len() as u64);
            store.wait_durable(&ctx, SCOPE, end).await.expect("flushes");
            phase1_end = end;
            phase1.extend_from_slice(&g);
            // Read-back through the store: what was acked is served.
            let chunk = store
                .read_log(&ctx, SCOPE, Lsn(0), 1 << 20)
                .await
                .expect("reads");
            assert_eq!(chunk.bytes.len() as u64, phase1_end.0, "ack covers the group");
        }

        // THE POWER CUT. Everything acked from here is a lie.
        cut.store(true, Ordering::SeqCst);
        let mut cut_end = phase1_end;
        for i in 7..=9u64 {
            let g = group_bytes(i, &[0xD0 + i as u8; 64], cut_end.0);
            store
                .append(&ctx, SCOPE, Epoch(1), cut_end, &g, meta(i))
                .await
                .expect("the lie accepts appends");
            cut_end = Lsn(cut_end.0 + g.len() as u64);
            store
                .wait_durable(&ctx, SCOPE, cut_end)
                .await
                .expect("the lie acks durability");
        }

        // Process death: drop every in-memory trace of the store.
        drop(store);
        drop(dev);

        // Reopen on the RAW device — the cut writes never reached it.
        let raw = Arc::new(GlommioBlockDevice::new(dir.clone()));
        let revived = LogStore::open_with(
            raw,
            Config { cache_cap: 1 << 20, segment_size: 1 << 20 },
        )
        .await
        .expect("recovers through the silent-loss tail");
        assert_eq!(
            revived.durable_lsn(SCOPE).expect("durable"),
            phase1_end,
            "the acknowledged prefix is the recovery point — the cut's lies are gone"
        );
        let chunk = revived
            .read_log(&ctx, SCOPE, Lsn(0), 1 << 20)
            .await
            .expect("reads");
        assert_eq!(
            chunk.bytes, phase1,
            "the acknowledged prefix replays byte-identical through a real reopen"
        );

        // The store resumes writing at the true end, and the resumed
        // bytes are durable on the (now honest) device.
        let resume = group_bytes(10, &[0xEE; 64], phase1_end.0);
        revived
            .append(&ctx, SCOPE, Epoch(1), phase1_end, &resume, meta(10))
            .await
            .expect("resumes");
        let end = Lsn(phase1_end.0 + resume.len() as u64);
        revived.wait_durable(&ctx, SCOPE, end).await.expect("flushes");
        drop(revived);

        let again = LogStore::open_with(
            Arc::new(GlommioBlockDevice::new(dir)),
            Config { cache_cap: 1 << 20, segment_size: 1 << 20 },
        )
        .await
        .expect("reopens again");
        assert_eq!(
            again.durable_lsn(SCOPE).expect("durable"),
            end,
            "post-cut-resume writes are really durable"
        );
    });

    let _ = std::fs::remove_dir_all(dir_cleanup);
}
