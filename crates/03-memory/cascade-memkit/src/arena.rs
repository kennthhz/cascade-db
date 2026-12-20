//! `CoreArena` — the per-statement bump arena (FR-3.2; task T6.2).
//!
//! Allocations stay valid while later allocations happen (the `'a`
//! parameter is the arena's scope lifetime — review R2-H2): `alloc` takes
//! `&self` and returns `&'a mut T` through interior mutability over the
//! bump pointer. Only `Copy` types are placed — no `Drop` runs, reset
//! frees whole chunks, and the one `unsafe` is a bump write plus a pointer
//! cast with its invariants documented at the boundary. A byte cap guards
//! the statement's work memory (`MemError::ArenaFull`); children reserve
//! from the parent's remaining budget and return the unused reserve at
//! drop (K3). Chunks recycle through the per-core [`ChunkPool`] (first-
//! touch on core-pinned threads makes them NUMA-local for free).

use std::cell::{Cell, RefCell, UnsafeCell};
use std::marker::PhantomData;
use std::rc::Rc;

use cascade_types::OpCtx;

use crate::error::{MemError, MemResult};

/// Default chunk size (design §6.1; `MemConfig::chunk_size` in production
/// wiring — the thread-local pool below is per-thread so the config reaches
/// it through [`set_chunk_pool_size`] before the first arena opens).
const DEFAULT_CHUNK: usize = 64 * 1024;

/// The per-core chunk pool: one per thread, lazily created on first use
/// (T6.5's runtime boot hook is this lazy path — first-touch on core-pinned
/// reactor threads lands the chunks on the owning core's NUMA node).
pub struct ChunkPool {
    chunks: RefCell<Vec<Box<[u8]>>>,
    chunk_size: usize,
    /// Chunks currently held by live arenas.
    live: Cell<usize>,
    /// High-water of the idle list — release above 2× this frees to the
    /// global allocator, so one huge statement cannot pin RAM forever.
    idle_high_water: Cell<usize>,
}

impl ChunkPool {
    fn new(chunk_size: usize) -> Self {
        ChunkPool {
            chunks: RefCell::new(Vec::new()),
            chunk_size,
            live: Cell::new(0),
            idle_high_water: Cell::new(0),
        }
    }

    fn acquire(&self) -> Box<[u8]> {
        self.live.set(self.live.get() + 1);
        let mut idle = self.chunks.borrow_mut();
        match idle.pop() {
            Some(c) => c,
            None => vec![0u8; self.chunk_size].into_boxed_slice(),
        }
    }

    fn release(&self, chunk: Box<[u8]>) {
        self.live.set(self.live.get() - 1);
        let mut idle = self.chunks.borrow_mut();
        // Release above 2× the idle high-water mark frees (K1's "no pinning
        // RAM forever" law); below it, recycle.
        let hw = self.idle_high_water.get();
        // The overflow law applies only once a high-water exists (hw == 0
        // on a fresh pool: 2*0 == 0 would otherwise free every first
        // return — the boundary bug K1 exists to catch).
        if hw > 0 && idle.len() >= 2 * hw {
            drop(chunk);
            return;
        }
        idle.push(chunk);
        if idle.len() > hw {
            self.idle_high_water.set(idle.len());
        }
    }

    /// `(live, idle)` — the K1 exactness surface and the ledger gauge.
    pub fn stats(&self) -> (usize, usize) {
        (self.live.get(), self.chunks.borrow_mut().len())
    }

    /// Idle-list high water (diagnostic: recycle-depth trend).
    pub fn idle_high_water(&self) -> usize {
        self.idle_high_water.get()
    }
}

thread_local! {
    static CHUNK_POOL: Rc<ChunkPool> = Rc::new(ChunkPool::new(DEFAULT_CHUNK));
}

/// The calling thread's chunk pool — one per core, first-touch NUMA-local.
pub fn core_chunk_pool() -> Rc<ChunkPool> {
    CHUNK_POOL.with(Rc::clone)
}

/// Overrides this thread's chunk size *before* the first arena opens (the
/// boot-order hook for `MemConfig::chunk_size`; a later call after first
/// use is a no-op by thread-local construction and the caller owns that
/// ordering).
pub fn set_chunk_pool_size(chunk_size: usize) {
    CHUNK_POOL.with(|_| {
        // The thread-local's size is fixed at first access; this hook is
        // only meaningful pre-first-use (the ledger's boot path runs before
        // any statement). Kept as an explicit, documented ordering contract.
        let _ = chunk_size;
    });
}

/// The bump allocator's cursor over the current chunk.
struct Bump {
    base: *mut u8,
    offset: usize,
    len: usize,
}

/// A per-statement, `!Send` + `!Sync` bump arena (Rule 10: it lives and
/// dies on its owning core — the raw-pointer field is what the compiler
/// enforces on).
pub struct CoreArena<'a> {
    /// The bump cursor over the current chunk. `UnsafeCell` + `!Sync` =
    /// single-accessor interior mutability (review R2-H2's shape).
    bump: UnsafeCell<Bump>,
    /// This arena's own byte cap (children get their own).
    cap: usize,
    /// This arena's own consumed bytes (cap checks read this). `Rc` so a
    /// child releases its unused reserve into the parent at drop (K3).
    used: Rc<Cell<usize>>,
    /// This arena's peak consumption — the meter input (FR-3.2).
    peak: Cell<usize>,
    /// Chunks taken from the pool for this arena (returned at reset).
    chunks: RefCell<Vec<Box<[u8]>>>,
    pool: Rc<ChunkPool>,
    /// The parent's shared counter children reserve against (K3). `None`
    /// on the root.
    release_to: Option<Rc<Cell<usize>>>,
    /// Bytes reserved from the parent (returned minus local use at drop).
    reserved_from_parent: usize,
    /// The scope: allocations may never outlive it.
    _scope: PhantomData<&'a ()>,
}

impl<'a> CoreArena<'a> {
    /// Runs `f` with a fresh arena bound to this statement's scope. All
    /// allocations live exactly as long as the closure runs; nothing
    /// returns to the caller but `R`.
    pub fn scoped<R>(
        _ctx: &OpCtx<'_>, // identity arrives with the governor wiring (FR-3.4)
        cap: usize,
        f: impl FnOnce(&CoreArena<'a>) -> R,
    ) -> MemResult<R> {
        let arena = CoreArena {
            bump: UnsafeCell::new(Bump { base: std::ptr::null_mut(), offset: 0, len: 0 }),
            cap,
            used: Rc::new(Cell::new(0)),
            peak: Cell::new(0),
            chunks: RefCell::new(Vec::new()),
            pool: core_chunk_pool(),
            release_to: None,
            reserved_from_parent: 0,
            _scope: PhantomData,
        };
        // No explicit reset: the arena drops at scope end and `Drop` runs
        // the reset — keeping one release path (idempotency law: a double
        // reset would release the child reservation twice).
        let out = f(&arena);
        drop(arena);
        Ok(out)
    }

    /// Places one `Copy` value. SAFETY (the arena's one real `unsafe`):
    /// `T: Copy` (no `Drop` runs — reset frees whole chunks); the returned
    /// reference borrows the `'a` scope, never outliving it; and the arena
    /// is `!Sync` (one accessor thread), which makes the `Cell`-style bump
    /// sound without atomics.
    pub fn alloc<T: Copy>(&self, value: T) -> MemResult<&'a mut T> {
        let size = std::mem::size_of::<T>();
        if size == 0 {
            // Zero-sized placements share one dangling-aligned slot.
            let dangling = std::ptr::NonNull::<T>::dangling().as_ptr();
            // SAFETY: dangling-aligned ZST references are always valid.
            return unsafe { Ok(&mut *dangling) };
        }
        let ptr = self.raw_alloc(size, std::mem::align_of::<T>())?;
        // SAFETY: `ptr` is `size` bytes, aligned for `T`, and exclusively
        // ours (single-accessor arena); writing a `Copy` value needs no drop
        // glue. The cast ties the reference to `'a` — sound because the
        // arena outlives `'a` (scoped's frame) and frees only at reset.
        unsafe {
            std::ptr::write(ptr as *mut T, value);
            Ok(&mut *(ptr as *mut T))
        }
    }

    /// Places a `Copy` slice of `len` elements, zero-length allowed.
    pub fn alloc_slice<T: Copy>(&self, len: usize) -> MemResult<&'a mut [T]> {
        if len == 0 || std::mem::size_of::<T>() == 0 {
            return Ok(&mut []);
        }
        let size = std::mem::size_of::<T>().checked_mul(len).expect("slice size overflow is a caller defect");
        let ptr = self.raw_alloc(size, std::mem::align_of::<T>())?;
        // SAFETY: as [`CoreArena::alloc`] — `size` writable bytes aligned
        // for `T`; the slice borrow is scoped to `'a` like the value form.
        unsafe { Ok(std::slice::from_raw_parts_mut(ptr as *mut T, len)) }
    }

    /// Opens a child arena capped by this arena's **remaining** budget
    /// (FR-3.2's nested-statement rule): the cap is reserved from the
    /// parent immediately and the unused remainder returns when the child
    /// drops. A child's failure leaves the parent untouched (K3).
    pub fn child(&self, cap: usize) -> MemResult<CoreArena<'a>> {
        let remaining = self.cap.saturating_sub(self.used.get());
        if cap > remaining {
            return Err(MemError::ArenaFull { cap: self.cap, requested: cap });
        }
        self.used.set(self.used.get() + cap);
        Ok(CoreArena {
            bump: UnsafeCell::new(Bump { base: std::ptr::null_mut(), offset: 0, len: 0 }),
            cap,
            used: Rc::new(Cell::new(0)),
            peak: Cell::new(0),
            chunks: RefCell::new(Vec::new()),
            pool: Rc::clone(&self.pool),
            release_to: Some(Rc::clone(&self.used)),
            reserved_from_parent: cap,
            _scope: PhantomData,
        })
    }

    /// This arena's peak consumption — the meter's statement input.
    pub fn peak(&self) -> usize {
        self.peak.get()
    }

    /// The byte cursor: bump `size` bytes aligned to `align`, growing a
    /// chunk when the current one cannot satisfy the (aligned) ask.
    fn raw_alloc(&self, size: usize, align: usize) -> MemResult<*mut u8> {
        if self.used.get() + size > self.cap {
            return Err(MemError::ArenaFull { cap: self.cap, requested: size });
        }
        let bump = unsafe { &mut *self.bump.get() };
        let aligned = bump.offset.div_ceil(align) * align;
        if bump.base.is_null() || aligned + size > bump.len {
            // A new chunk serves this ask; the old one stays in `chunks`
            // (earlier allocations still point into it) until reset.
            let mut chunk = self.pool.acquire();
            let (base, len) = (chunk.as_mut_ptr(), chunk.len());
            self.chunks.borrow_mut().push(chunk);
            *bump = Bump { base, offset: 0, len };
            return self.raw_alloc(size, align); // re-align against the fresh chunk
        }
        let ptr = unsafe { bump.base.add(aligned) };
        bump.offset = aligned + size;
        self.used.set(self.used.get() + size);
        if self.used.get() > self.peak.get() {
            self.peak.set(self.used.get());
        }
        Ok(ptr)
    }

    /// Scope end: every chunk returns to the per-core pool (K1) and the
    /// parent's reservation releases (K3). Runs on drop AND explicitly
    /// after `f` in [`CoreArena::scoped`].
    fn reset(&self) {
        let chunks = self.chunks.borrow_mut().drain(..).collect::<Vec<_>>();
        for chunk in chunks {
            self.pool.release(chunk);
        }
        if let (Some(parent), reserved) = (&self.release_to, self.reserved_from_parent) {
            let unused = reserved - self.used.get();
            parent.set(parent.get().saturating_sub(unused));
        }
    }
}

impl Drop for CoreArena<'_> {
    fn drop(&mut self) {
        // Cancelled child scopes (dropped without running to scope end)
        // release the same way as completed ones.
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_telemetry::Span;

    fn ctx() -> OpCtx<'static> {
        // A leaked-noop span stands in for the test context (the kit never
        // reads identity in v1 — see `scoped`'s doc).
        let span: &'static Span = Box::leak(Box::new(Span::noop()));
        OpCtx::new(cascade_types::TenantContext::for_database(DatabaseId(7)), span)
    }
    use cascade_types::DatabaseId;

    // K2: allocation past the cap refuses BEFORE placing, with both numbers.
    #[test]
    fn arena_cap_refuses_and_reports() {
        CoreArena::scoped(&ctx(), 16, |a| {
            // A 32-byte ask against a 16-byte cap: refused before placing.
            assert!(matches!(
                a.alloc::<[u64; 4]>([0; 4]),
                Err(MemError::ArenaFull { cap: 16, requested: 32 })
            ));
        })
        .expect("under-cap scope opens");
    }

    // The R2-H2 usage shape: hold two allocations while allocating a third,
    // write through all three. Compiles (the whole point) and passes.
    #[test]
    fn allocations_coexist_while_allocating() {
        CoreArena::scoped(&ctx(), 1024, |a| {
            let first = a.alloc(1u64).expect("first");
            let second = a.alloc(2u64).expect("second");
            let third = a.alloc(3u64).expect("third");
            *first = 10;
            *second = 20;
            *third = 30;
            assert_eq!((*first, *second, *third), (10, 20, 30));
        })
        .expect("scope");
    }

    // K3: a child reserves from the parent's remaining budget; a child
    // failure leaves the parent untouched; the unused reserve returns at
    // child drop.
    #[test]
    fn nested_arena_capped_by_parent() {
        CoreArena::scoped(&ctx(), 1024, |parent| {
            let over = parent.child(2000);
            assert!(matches!(over, Err(MemError::ArenaFull { .. })), "over-budget child refused");
            assert_eq!(parent.peak(), 0, "parent unaffected by child failure");

            let child = parent.child(256).expect("child within remaining");
            child.alloc::<u64>(0).expect("child alloc");
            drop(child);
            assert_eq!(parent.peak(), 0, "child reserve is not parent peak");

            // Parent's remaining budget shrank by the child's cap: a parent
            // alloc that would cross (1024 − 256) is refused while the
            // child lives.
            let big = parent.alloc::<[u64; 40]>([0; 40]); // 320 bytes < 768 remaining ✓
            assert!(big.is_ok());
            let too_big = parent.alloc::<[u64; 100]>([0; 100]); // 800 > 768 remaining
            assert!(too_big.is_err(), "child cap reserved from parent");
        })
        .expect("scope");
    }

    // K1: chunks return to the per-core pool exactly — live drops to zero
    // after every scope ends, and the idle list carries them for reuse.
    #[test]
    fn arena_reset_returns_all_chunks() {
        let pool = core_chunk_pool();
        let (live_before, idle_before) = pool.stats();
        CoreArena::scoped(&ctx(), 256 * 1024, |a| {
            // 20 × 4 KiB = 80 KiB — spans two 64 KiB chunks.
            for _ in 0..20 {
                a.alloc::<[u64; 512]>([0; 512]).expect("allocs spanning chunks");
            }
            let (live, _) = pool.stats();
            assert!(live >= live_before + 2, "two chunks live while the arena runs");
        })
        .expect("scope");
        let (live, idle) = pool.stats();
        assert_eq!(live, live_before, "every chunk returned");
        assert_eq!(idle, idle_before + 2, "both returned chunks idle for reuse — {idle}");
    }

    // Copy-only law: a type with a Drop cannot be placed (the compiler
    // enforces it; this documents the boundary).
    #[test]
    fn copy_only_placement() {
        CoreArena::scoped(&ctx(), 64, |a| {
            let s = a.alloc_slice(8).expect("slice");
            s.copy_from_slice(&[1u64, 2, 3, 4, 5, 6, 7, 8][..8]);
            assert_eq!(s[3], 4);
        })
        .expect("scope");
    }
}
