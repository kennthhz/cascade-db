//! A failed manifest sync must not wedge every later manifest write.
//!
//! S19 makes the file whose sync failed refuse every later operation, and
//! since PR #15's M8 fix that holds device-wide on the real device too (the
//! fake always did). The manifest is written through a fixed temp name, so
//! one failed sync of `MANIFEST.tmp` used to poison every later manifest
//! write for the life of the process: no fence, no scope change, no
//! stream recovery could ever succeed again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cascade_logstore::LogStore;
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{BlockDevice, BlockHandle, FileId, FileName, IoError, KeyRef, OpCtx};
use cascade_types::{AlignedBuf, Epoch, LocalBoxFuture, ScopeId};

/// Fails the next sync of `MANIFEST.tmp` once armed, through the fake's
/// own S19 injection (so the file really is poisoned).
struct ManifestFault {
    inner: MemBlockDevice,
    armed: Arc<AtomicBool>,
    names: Arc<Mutex<HashMap<FileId, FileName>>>,
}

struct FaultHandle {
    inner: Box<dyn BlockHandle>,
    dev: MemBlockDevice,
    armed: Arc<AtomicBool>,
    names: Arc<Mutex<HashMap<FileId, FileName>>>,
}

impl BlockDevice for ManifestFault {
    fn local(&self) -> Box<dyn BlockHandle> {
        Box::new(FaultHandle {
            inner: self.inner.local(),
            dev: self.inner.clone(),
            armed: self.armed.clone(),
            names: self.names.clone(),
        })
    }
}

impl BlockHandle for FaultHandle {
    fn open(&self, ctx: &OpCtx<'_>, name: &FileName, create: bool) -> LocalBoxFuture<'_, Result<FileId, IoError>> {
        let fut = self.inner.open(ctx, name, create);
        let names = self.names.clone();
        let name = name.clone();
        Box::pin(async move {
            let f = fut.await?;
            names.lock().unwrap().insert(f, name);
            Ok(f)
        })
    }
    fn read_at(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, buf: AlignedBuf) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        self.inner.read_at(ctx, f, off, buf)
    }
    fn write_at(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, buf: AlignedBuf) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        self.inner.write_at(ctx, f, off, buf)
    }
    fn sync(&self, ctx: &OpCtx<'_>, f: FileId) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let is_tmp = self.names.lock().unwrap().get(&f).is_some_and(|n| n.0 == "MANIFEST.tmp");
        if is_tmp && self.armed.swap(false, Ordering::SeqCst) {
            self.dev.inject_sync_failure();
        }
        self.inner.sync(ctx, f)
    }
    fn len(&self, f: FileId) -> LocalBoxFuture<'_, Result<u64, IoError>> {
        self.inner.len(f)
    }
    fn allocate(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, len: u64) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.allocate(ctx, f, off, len)
    }
    fn punch_hole(&self, ctx: &OpCtx<'_>, f: FileId, off: u64, len: u64) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.punch_hole(ctx, f, off, len)
    }
    fn remove(&self, ctx: &OpCtx<'_>, name: &FileName) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.remove(ctx, name)
    }
    fn rename(&self, ctx: &OpCtx<'_>, from: &FileName, to: &FileName) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.rename(ctx, from, to)
    }
    fn list(&self) -> LocalBoxFuture<'_, Result<Vec<FileName>, IoError>> {
        self.inner.list()
    }
    fn sync_namespace(&self) -> LocalBoxFuture<'_, Result<(), IoError>> {
        self.inner.sync_namespace()
    }
}

#[test]
fn a_failed_manifest_sync_does_not_wedge_later_manifest_writes() {
    futures_lite::future::block_on(async {
        let armed = Arc::new(AtomicBool::new(false));
        let dev = Arc::new(ManifestFault {
            inner: MemBlockDevice::new(),
            armed: armed.clone(),
            names: Arc::default(),
        });
        let store = LogStore::open(dev).await.expect("opens");
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let key = KeyRef { key_id: 1 };
        store.create_scope(&ctx, ScopeId(7), Epoch(1), key).await.expect("scope");

        armed.store(true, Ordering::SeqCst);
        assert!(
            store.open_writer(&ctx, ScopeId(7), Epoch(2)).await.is_err(),
            "the fence's manifest sync fails"
        );
        assert!(!armed.load(Ordering::SeqCst), "the fault hit the manifest");

        // The device is healthy again: the next fence must go through.
        store
            .open_writer(&ctx, ScopeId(7), Epoch(3))
            .await
            .expect("a later manifest write succeeds");
        store
            .create_scope(&ctx, ScopeId(8), Epoch(1), key)
            .await
            .expect("and so does a scope change");
    });
}
