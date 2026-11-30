//! The glommio `BlockDevice` (storage-layer-design.md §4.8, step M3):
//! `DmaFile` O_DIRECT reads and writes on the calling reactor's own
//! ring — the I/O core of `CoreStorage`, wrapped in `WalHandle`'s
//! watchdog. (WSL2 + glommio 0.9 drops a CQE roughly once per few
//! thousand ops; a bounded wait plus re-issue turns the hang into a
//! retry, and both reads and idempotent pwrite/fdatasync survive a
//! superseded late completion.)
//!
//! Promises (§4.8): offsets and lengths are multiples of 4 KiB and buffers
//! are `AlignedBuf`; a write followed by a successful `sync` survives a
//! crash, an unsynced one may not; **a failed sync is permanent (S19)** —
//! the file is poisoned, every later operation reports failure, and
//! retrying the sync proves nothing; `rename` is atomic and durable once
//! `sync_namespace` returns; names are flat within the device's root —
//! no caller ever sees a path.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use cascade_storage_api::{BlockDevice, BlockHandle, FileName, FileId, IoError, OpCtx};
use cascade_types::{AlignedBuf, LocalBoxFuture};
use glommio::io::DmaFile;

/// Watchdog bound for one ring op — `WalHandle`'s bound, for the same
/// reason (the doc comment there holds for DMA I/O too).
const OP_WATCHDOG: Duration = Duration::from_millis(250);
/// Give up after this many firings: an honest error, not a stall.
const OP_ATTEMPTS: usize = 3;

const BLOCK: u64 = 4096;

fn check_aligned(off: u64, len: usize) -> Result<(), IoError> {
    if off % BLOCK != 0 || len as u64 % BLOCK != 0 {
        return Err(IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "offsets and lengths are multiples of 4 KiB (§4.8)",
        )));
    }
    Ok(())
}

fn io(e: impl std::fmt::Display) -> IoError {
    IoError(std::io::Error::other(e.to_string()))
}

/// The device: one root directory namespace, shared by every core
/// (`Send + Sync`); each `local()` handle keeps its own reactor-bound
/// `DmaFile` cache.
pub struct GlommioBlockDevice {
    root: PathBuf,
    /// Files whose sync failed (S19), shared by every handle and core of
    /// this device: the contract says every LATER operation on such a
    /// file fails, and both stores take a fresh `local()` handle per
    /// operation — a per-handle record was forgotten on the next call.
    /// Cleared only by removing the file, or by a rename that replaces it.
    poisoned: std::sync::Arc<std::sync::Mutex<HashSet<FileName>>>,
}

thread_local! {
    /// The per-(root, thread) open-file cache — the per-core handle cache
    /// (§8.1). `local()` hands out a fresh handle on every call (the
    /// contract's owned-handle shape), and without shared state every
    /// handle started with an empty file cache: a page-store read miss, a
    /// log-store flush, each paid a fresh `dma_open` per file. The cache
    /// is keyed by the device root and lives on the thread that opened
    /// the files — the `DmaFile`s are reactor-bound, and the thread_local
    /// returns them to their own reactor at thread exit. Handles share it
    /// freely: two handles on one core are the same core (§4.8's rule is
    /// about *crossing* cores, never about sharing within one).
    ///
    /// Pure cache: an evicted entry simply re-opens on next use. The cap
    /// bounds open file descriptors on long-lived threads.
    static SHARED_FILES: RefCell<HashMap<PathBuf, HashMap<FileName, Rc<DmaFile>>>> =
        RefCell::new(HashMap::new());
}

/// Runs `f` over the calling thread's open-file cache for `root`
/// (creating it, and evicting past the cap, as needed). The cache cannot
/// be handed out of `with` — the work happens inside.
fn with_shared_files<R>(
    root: &std::path::Path,
    f: impl FnOnce(&mut HashMap<FileName, Rc<DmaFile>>) -> R,
) -> R {
    SHARED_FILES.with(|cell| {
        let mut map = cell.borrow_mut();
        let files = map.entry(root.to_path_buf()).or_default();
        if files.len() > SHARED_FILES_CAP {
            // Arbitrary eviction (drain the overflow — no LRU
            // bookkeeping for a cache whose miss is one `dma_open`).
            let excess = files.len() - SHARED_FILES_CAP;
            for name in files.keys().take(excess).cloned().collect::<Vec<_>>() {
                files.remove(&name);
            }
        }
        f(files)
    })
}

const SHARED_FILES_CAP: usize = 1024;

impl GlommioBlockDevice {
    /// A device over `root`. The directory is created lazily on first
    /// `open(create = true)`, like `StorageManager::mount` did.
    pub fn new(root: PathBuf) -> Self {
        GlommioBlockDevice {
            root,
            poisoned: std::sync::Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    fn is_poisoned(&self, name: &FileName) -> bool {
        self.poisoned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
    }

    fn path_of(&self, name: &FileName) -> PathBuf {
        self.root.join(&name.0)
    }
}

impl BlockDevice for GlommioBlockDevice {
    fn local(&self) -> Box<dyn BlockHandle> {
        Box::new(GlommioHandle {
            dev: self.clone_shallow(),
            ids: RefCell::new(HashMap::new()),
            poisoned: RefCell::new(HashSet::new()),
            next_id: RefCell::new(0),
        })
    }
}

impl GlommioBlockDevice {
    // The device is copied by handle construction; it is just a root path.
    fn clone_shallow(&self) -> GlommioBlockDevice {
        GlommioBlockDevice {
            root: self.root.clone(),
            poisoned: std::sync::Arc::clone(&self.poisoned),
        }
    }
}

/// One core's handle. `!Send` by construction: `Rc`/`RefCell` state and
/// reactor-bound `DmaFile`s never leave the opening core (§4.8, I2).
struct GlommioHandle {
    dev: GlommioBlockDevice,
    ids: RefCell<HashMap<FileId, FileName>>,
    poisoned: RefCell<HashSet<FileId>>,
    next_id: RefCell<u64>,
}

impl GlommioHandle {
    /// The aligned write path shared by `write_at` and `allocate` — an
    /// inherent async fn so no boxed capture ever mixes two lifetimes.
    async fn write_file(&self, f: FileId, off: u64, buf: &AlignedBuf) -> Result<(), IoError> {
        check_aligned(off, buf.len())?;
        self.check_poisoned(f)?;
        let (_, file) = self.file(f).await?;
        // DmaFile::write_at consumes the buffer; each watchdog attempt
        // builds a fresh DMA copy (the bytes are the caller's, and a
        // pwrite of the same bytes at an explicit offset is idempotent).
        let file = &file;
        let buf = &buf;
        let written = self
            .guarded("write", || {
                let mut dma = glommio::allocate_dma_buffer(buf.len());
                dma.as_bytes_mut().copy_from_slice(buf.as_slice());
                async move { file.write_at(dma, off).await.map_err(io) }
            })
            .await?;
        if written as usize != buf.len() {
            return Err(io(format!("short write: {written} of {} bytes", buf.len())));
        }
        Ok(())
    }

    fn check_poisoned(&self, f: FileId) -> Result<(), IoError> {
        let device_wide = self
            .ids
            .borrow()
            .get(&f)
            .is_some_and(|name| self.dev.is_poisoned(name));
        if device_wide || self.poisoned.borrow().contains(&f) {
            return Err(IoError(std::io::Error::other(
                "file failed a sync; contents since the last successful sync are unknown (S19)",
            )));
        }
        Ok(())
    }

    /// The open `DmaFile` for `f`, opening through the O_DIRECT path on
    /// first touch.
    async fn file(&self, f: FileId) -> Result<(FileName, Rc<DmaFile>), IoError> {
        self.check_poisoned(f)?;
        let name = self
            .ids
            .borrow()
            .get(&f)
            .cloned()
            .ok_or_else(|| io("no such file id"))?;
        if let Some(rc) = with_shared_files(&self.dev.root, |m| m.get(&name).cloned()) {
            return Ok((name, rc));
        }
        let path = self.dev.path_of(&name);
        let file = glommio::io::OpenOptions::new()
            .read(true)
            .write(true)
            .dma_open(path)
            .await
            .map_err(io)?;
        let rc = Rc::new(file);
        with_shared_files(&self.dev.root, |m| m.insert(name.clone(), Rc::clone(&rc)));
        Ok((name, rc))
    }

    /// `WalHandle`'s bounded-wait-plus-re-issue around one ring op: a
    /// watchdog firing drops the stalled future and builds a fresh one —
    /// reads and idempotent pwrite/fdatasync survive a superseded late
    /// completion (the io.rs doc comment holds for DMA I/O too). The race
    /// is over `timer::sleep` rather than `timer::timeout`, whose bound
    /// pairs the future's Ok type with its error payload — read's error
    /// payload is `()`, so timeout refuses it; sleep has no such law.
    /// A REAL op error is returned immediately, never retried: §4.8/S19
    /// forbid retrying a failed `sync` and trusting the retry, and a
    /// failed read/write is not the watchdog's to mask.
    async fn guarded<T, Fut, F>(&self, op: &'static str, make: F) -> Result<T, IoError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, IoError>>,
    {
        enum Outcome<T> {
            Done(Result<T, IoError>),
            TimedOut,
        }
        for attempt in 0..OP_ATTEMPTS {
            let outcome;
            {
                let fut = make();
                let timer = glommio::timer::sleep(OP_WATCHDOG);
                futures_lite::pin!(fut, timer);
                outcome = futures_lite::future::race(
                    async move { Outcome::Done(fut.await) },
                    async move {
                        timer.await;
                        Outcome::TimedOut
                    },
                )
                .await;
            }
            match outcome {
                Outcome::Done(r) => return r,
                Outcome::TimedOut => {
                    if attempt + 1 == OP_ATTEMPTS {
                        return Err(io(format!(
                            "{op} stalled past the watchdog {OP_ATTEMPTS} times — \
                             the op may or may not have completed; trust nothing"
                        )));
                    }
                    // Re-issue: a superseded op that lands late is harmless
                    // by idempotence (io.rs).
                }
            }
        }
        unreachable!("the last attempt returns")
    }
}

impl BlockHandle for GlommioHandle {
    fn open(
        &self,
        _ctx: &OpCtx<'_>,
        name: &FileName,
        create: bool,
    ) -> LocalBoxFuture<'_, Result<FileId, IoError>> {
        let name = name.clone(); // own the capture: one lifetime, not two
        Box::pin(async move {
            if create {
                std::fs::create_dir_all(&self.dev.root).map_err(io)?;
            }
            let path = self.dev.path_of(&name);
            if create && !path.exists() {
                // A fresh O_DIRECT file: dma_open requires the file to
                // exist, so create it through a plain truncate-then-open.
                std::fs::File::create(&path).map_err(io)?;
            } else if !path.exists() {
                // A genuinely absent file must keep the NotFound kind —
                // the log store's scan treats "segment absent" as
                // end-of-stream and boot treats "manifest absent" as
                // first boot; any other error is a real I/O failure.
                return Err(IoError(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such file",
                )));
            }
            let file = glommio::io::OpenOptions::new()
                .read(true)
                .write(true)
                .dma_open(&path)
                .await
                .map_err(io)?;
            let id = FileId(*self.next_id.borrow());
            *self.next_id.borrow_mut() += 1;
            self.ids.borrow_mut().insert(id, name.clone());
            with_shared_files(&self.dev.root, |m| m.insert(name.clone(), Rc::new(file)));
            Ok(id)
        })
    }

    fn read_at(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        Box::pin(async move {
            check_aligned(off, buf.len())?;
            let (_, file) = self.file(f).await?;
            let len = buf.len();
            let mut buf = buf;
            let file = &file;
            let read = self
                .guarded("read", || async move {
                    file.read_at(off, len).await.map_err(io)
                })
                .await?;
            let bytes: &[u8] = &read;
            if bytes.len() < len {
                // Strict, like the fake: an unwritten range is the log
                // store's allocate() duty, never a silent zero-fill.
                return Err(io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short read: the file does not hold the requested range",
                )));
            }
            buf.as_mut_slice().copy_from_slice(bytes);
            Ok(buf)
        })
    }

    fn write_at(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        buf: AlignedBuf,
    ) -> LocalBoxFuture<'_, Result<AlignedBuf, IoError>> {
        Box::pin(async move {
            check_aligned(off, buf.len())?;
            self.write_file(f, off, &buf).await?;
            Ok(buf)
        })
    }

    fn sync(&self, _ctx: &OpCtx<'_>, f: FileId) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move {
            self.check_poisoned(f)?;
            let (_, file) = self.file(f).await?;
            let file = &file;
            match self
                .guarded("sync", || async move {
                    file.fdatasync().await.map_err(io)
                })
                .await
            {
                Ok(()) => Ok(()),
                Err(e) => {
                    // S19: a failed (or watchdog-lost, so possibly
                    // completed-but-unverifiable) sync is permanent —
                    // contents unknown, every later op refuses, retrying
                    // proves nothing.
                    self.poisoned.borrow_mut().insert(f);
                    if let Some(name) = self.ids.borrow().get(&f).cloned() {
                        self.dev
                            .poisoned
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name);
                    }
                    Err(e)
                }
            }
        })
    }

    fn len(&self, f: FileId) -> LocalBoxFuture<'_, Result<u64, IoError>> {
        Box::pin(async move {
            self.check_poisoned(f)?;
            let (_, file) = self.file(f).await?;
            file.file_size().await.map_err(io)
        })
    }

    fn allocate(
        &self,
        _ctx: &OpCtx<'_>,
        f: FileId,
        off: u64,
        len: u64,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        // The reserved range is materialized as zeroes through the aligned
        // write path (segments arrive preallocated, §5.2).
        Box::pin(async move {
            check_aligned(off, len as usize)?;
            let zeros = AlignedBuf::zeroed(len as usize);
            self.write_file(f, off, &zeros).await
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
            check_aligned(off, len as usize)?;
            self.check_poisoned(f)?;
            let (name, _) = self.file(f).await?;
            let path = self.dev.path_of(&name);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(io)?;
            let fd = std::os::unix::io::AsRawFd::as_raw_fd(&file);
            // FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE — the segment-reuse
            // reclaim (§5.6) rides the same syscall today's recycle rule
            // reserves.
            let rc = unsafe {
                libc::fallocate(
                    fd,
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    off as libc::off_t,
                    len as libc::off_t,
                )
            };
            if rc != 0 {
                return Err(io(std::io::Error::last_os_error()));
            }
            Ok(())
        })
    }

    fn remove(
        &self,
        _ctx: &OpCtx<'_>,
        name: &FileName,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let name = name.clone(); // own the capture
        Box::pin(async move {
            let path = self.dev.path_of(&name);
            std::fs::remove_file(&path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => io("no such file"),
                _ => io(e),
            })?;
            with_shared_files(&self.dev.root, |m| m.remove(&name));
            self.ids
                .borrow_mut()
                .retain(|_, n| *n != name);
            // A removed file's poison goes with it: a new file by that
            // name has no unknown contents.
            self.dev
                .poisoned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&name);
            Ok(())
        })
    }

    fn rename(
        &self,
        _ctx: &OpCtx<'_>,
        from: &FileName,
        to: &FileName,
    ) -> LocalBoxFuture<'_, Result<(), IoError>> {
        let (from, to) = (from.clone(), to.clone()); // own the captures
        Box::pin(async move {
            // Atomic on the same filesystem (§4.8): the manifest replace
            // order rides write → sync → rename → sync_namespace.
            std::fs::rename(self.dev.path_of(&from), self.dev.path_of(&to)).map_err(io)?;
            {
                // The poison follows the file: `to` is now `from`'s
                // contents, and `from` no longer exists.
                let mut p = self.dev.poisoned.lock().unwrap_or_else(|e| e.into_inner());
                let was = p.remove(&from);
                p.remove(&to);
                if was {
                    p.insert(to.clone());
                }
            }
            {
                let mut ids = self.ids.borrow_mut();
                ids.retain(|_, n| *n != to);
                for n in ids.values_mut() {
                    if *n == from {
                        *n = to.clone();
                    }
                }
            }
            with_shared_files(&self.dev.root, |m| {
                if let Some(rc) = m.remove(&from) {
                    m.insert(to.clone(), rc);
                }
            });
            Ok(())
        })
    }

    fn list(&self) -> LocalBoxFuture<'_, Result<Vec<FileName>, IoError>> {
        Box::pin(async move {
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&self.dev.root).map_err(io)? {
                let entry = entry.map_err(io)?;
                if entry.file_type().map_err(io)?.is_file() {
                    names.push(FileName(entry.file_name().to_string_lossy().into_owned()));
                }
            }
            names.sort();
            Ok(names)
        })
    }

    fn sync_namespace(&self) -> LocalBoxFuture<'_, Result<(), IoError>> {
        Box::pin(async move {
            // fsync the directory: makes creates, removes and renames
            // durable (§4.8 crash semantics).
            std::fs::create_dir_all(&self.dev.root).map_err(io)?;
            let dir = std::fs::File::open(&self.dev.root).map_err(io)?;
            dir.sync_all().map_err(io)
        })
    }
}
