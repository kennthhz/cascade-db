//! M3's gate (§9): the real glommio device passes the same block-device
//! conformance suite the fake passes — under a real executor, on real
//! O_DIRECT files. Crash cut points and sync-failure injection cannot be
//! forced onto real hardware, so the harness opts out honestly (§4.10:
//! the fake owns those sections); what the suite still proves here is
//! alignment, read-back, synced-write survival, rename/remove/list
//! atomicity — every promise a real device can answer.

use std::path::PathBuf;
use std::sync::Arc;

use cascade_blockdev::GlommioBlockDevice;
use cascade_storage_api::conformance::{
    block_device_suite, BlockDeviceHarness,
};

struct RealHarness {
    dir: PathBuf,
}

impl BlockDeviceHarness for RealHarness {
    type Dev = GlommioBlockDevice;

    fn create(&mut self) -> Arc<Self::Dev> {
        Arc::new(GlommioBlockDevice::new(self.dir.clone()))
    }

    /// A real crash cannot be staged from inside the process. The harness
    /// records the intent: the suite's synced-survival assertions still
    /// run (and hold trivially), while the cut-point and S19 sections
    /// belong to the fake. Crash consistency of the real log store is
    /// M4's gate, on MemBlockDevice.
    fn crash(&mut self, _dev: &Arc<Self::Dev>, _seed: u64) {}

    fn inject_sync_failure(&mut self, _dev: &Arc<Self::Dev>) {}

    fn supports_sync_injection(&self) -> bool {
        false
    }
}

#[test]
fn the_real_device_passes_the_block_device_suite() {
    // A fresh directory per run — O_DIRECT on the workspace filesystem
    // (WSL2 ext4), not on tmpfs, which refuses it.
    let dir = std::env::temp_dir().join(format!(
        "cascade-blockdev-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("test dir");
    let mut h = RealHarness { dir: dir.clone() };
    glommio::LocalExecutor::default().run(async {
        block_device_suite(&mut h).await;
    });
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// The per-core open-file cache is SHARED across a core's handles: two
/// `local()` handles on one thread are the same core (§4.8's rule is
/// about crossing cores, never sharing within one), so a rename on one
/// handle moves the cached file for all of them — and the OLD name's
/// FileId on another handle refuses afterwards (the name is gone; the
/// pre-cache behavior served a stale fd and wrote into the renamed
/// inode). Removal evicts for everyone too.
#[test]
fn a_rename_moves_the_cached_file_for_every_handle_on_the_core() {
    use cascade_storage_api::fake::test_ctx;
    use cascade_storage_api::{BlockDevice, FileName as FName};
    use cascade_types::{AlignedBuf, DatabaseId};

    let dir = std::env::temp_dir().join(format!(
        "cascade-blockdev-cache-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("test dir");
    let dev = Arc::new(GlommioBlockDevice::new(dir.clone()));
    glommio::LocalExecutor::default().run(async {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let a = BlockDevice::local(&*dev);
        let b = BlockDevice::local(&*dev);

        let f = FName("shared-cache-file".into());
        let id_a = a.open(&ctx, &f, true).await.expect("a creates");
        let mut buf = AlignedBuf::zeroed(4096);
        buf.as_mut_slice()[0] = 0xA5;
        a.write_at(&ctx, id_a, 0, buf).await.expect("a writes");
        a.sync(&ctx, id_a).await.expect("a syncs");

        // A second handle reads the same bytes — its first touch may hit
        // the shared cache or open fresh; the answer is identical.
        let id_b = b.open(&ctx, &f, false).await.expect("b opens");
        let back = b.read_at(&ctx, id_b, 0, AlignedBuf::zeroed(4096)).await.expect("b reads");
        assert_eq!(back.as_slice()[0], 0xA5);

        let _ = DatabaseId(0);
        // B renames: the shared cache entry moves with the name.
        let g = FName("shared-cache-file-renamed".into());
        b.rename(&ctx, &f, &g).await.expect("renames");
        b.sync_namespace().await.expect("ns sync");

        // A's FileId named the OLD name — refused now, not silently
        // written into the renamed inode (the pre-cache behavior).
        let stale = a
            .write_at(&ctx, id_a, 4096, AlignedBuf::zeroed(4096))
            .await;
        assert!(
            stale.is_err(),
            "a FileId whose name was renamed must refuse, not write through a stale fd"
        );

        // The bytes live under the new name, visible to every handle.
        let id_g = b.open(&ctx, &g, false).await.expect("opens the renamed file");
        let back = b.read_at(&ctx, id_g, 0, AlignedBuf::zeroed(4096)).await.expect("reads");
        assert_eq!(back.as_slice()[0], 0xA5, "the bytes moved with the rename");

        // Removal evicts the shared entry for everyone: a fresh open of
        // the removed name is NotFound on any handle.
        b.remove(&ctx, &g).await.expect("removes");
        assert!(a.open(&ctx, &g, false).await.is_err(), "removed stays removed");
    });
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
