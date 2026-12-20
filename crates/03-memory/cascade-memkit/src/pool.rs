//! `BufPool` — per-core recycled fixed-size buffers (FR-3.3; task T6.3).
//!
//! Send buffers, home-shard return (review R2-M2): an `Rc`-held pool would
//! be `!Send`, making the foreign-core fallback unimplementable — output
//! buffers cross cores legally (wire hands them to the I/O path). The pool
//! is `Send + Sync` (an `Arc`, an atomic gauge), but each per-core shard is
//! **touched only by its own core** (review TL-M5): foreign drops go to the
//! allocator, never pushed cross-core, so each shard list is a plain
//! non-atomic `Vec` — no CAS, no Treiber stack, no ABA surface at all.
//! The single-accessor invariant is debug-asserted through the
//! [`current_core`] thread-local (the runtime sets it at reactor boot,
//! task T6.5).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
use std::cell::UnsafeCell;

use crate::error::MemResult;

/// A core identity within one node (the runtime adapter maps its real
/// core ids onto this at reactor boot, task T6.5). Kept in memkit so the
/// kit stays decoupled from the executor contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreId(pub u32);

thread_local! {
    static CURRENT_CORE: std::cell::Cell<Option<CoreId>> = const { std::cell::Cell::new(None) };
}

/// Declares the calling thread's core (the runtime adapter does this at
/// reactor boot, T6.5). The pool's single-accessor discipline debug-asserts
/// against it.
pub fn set_current_core(core: CoreId) {
    CURRENT_CORE.with(|c| c.set(Some(core)));
}

/// The calling thread's declared core, if any.
pub fn current_core() -> Option<CoreId> {
    CURRENT_CORE.with(|c| c.get())
}

struct Shard<const SIZE: usize> {
    owner: CoreId,
    /// The free list — plain `Vec`, single-accessor (the owner core only).
    /// SAFETY (pool invariants): every access happens with
    /// `current_core() == Some(owner)` debug-asserted, so no two threads
    /// ever touch one shard.
    free: UnsafeCell<Vec<std::ptr::NonNull<[u8; SIZE]>>>,
}

/// A pool of fixed-`SIZE` recycled buffers, shared (`Send + Sync`) across
/// the node's cores, with per-core single-accessor shards.
pub struct BufPool<const SIZE: usize> {
    shards: Box<[Shard<SIZE>]>,
    /// Buffers returned to their home shard (the recycle counter).
    recycled: AtomicUsize,
    /// Buffers dropped on a foreign core and freed to the allocator.
    misses: AtomicUsize,
    self_ref: OnceLock<Weak<BufPool<SIZE>>>,
}

// SAFETY: the shards' raw-pointer free lists are each touched by exactly
// one thread (their owner core, debug-asserted via `current_core`); the
// atomics are standard. This is the pool's central invariant — see the
// module doc and review TL-M5.
unsafe impl<const SIZE: usize> Send for BufPool<SIZE> {}
unsafe impl<const SIZE: usize> Sync for BufPool<SIZE> {}

impl<const SIZE: usize> BufPool<SIZE> {
    /// The canonical constructor: builds inside `Arc::new` and wires the
    /// self-handle `PooledBuf` needs for its home-shard return.
    pub fn arced(cores: u32) -> Arc<Self> {
        assert!(cores > 0, "a pool for zero cores recycles nothing");
        let shards = (0..cores)
            .map(|i| Shard {
                owner: CoreId(i),
                free: UnsafeCell::new(Vec::new()),
            })
            .collect::<Vec<_>>();
        let pool = Arc::new(BufPool {
            shards: shards.into_boxed_slice(),
            recycled: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
            self_ref: OnceLock::new(),
        });
        let _ = pool.self_ref.set(Arc::downgrade(&pool));
        pool
    }

    fn shard(&self, core: CoreId) -> &Shard<SIZE> {
        debug_assert!(
            current_core() == Some(core),
            "shard access off the owning core ({core:?} while on {:?})",
            current_core()
        );
        let shard = &self.shards[core.0 as usize];
        debug_assert_eq!(shard.owner, core, "shard/owner table drift");
        shard
    }

    /// Takes a buffer for `core`'s shard: pops the shard's free list or
    /// falls to the global allocator. The caller's thread must have
    /// declared this core (debug-asserted).
    pub fn acquire(&self, core: CoreId) -> MemResult<PooledBuf<SIZE>> {
        let shard = self.shard(core);
        let ptr = unsafe {
            // SAFETY: single-accessor shard (debug-asserted above).
            (*shard.free.get()).pop()
        };
        let ptr = match ptr {
            Some(p) => p,
            None => {
                let b = Box::new([0u8; SIZE]);
                std::ptr::NonNull::from(Box::leak(b))
            }
        };
        let pool = self
            .self_ref
            .get()
            .expect("BufPool::arced built this pool")
            .upgrade()
            .expect("the caller's pool handle outlives this acquire");
        Ok(PooledBuf {
            ptr,
            home: core,
            pool,
        })
    }

    /// Returns a buffer to its home shard (single-accessor push).
    fn push_home(&self, core: CoreId, ptr: std::ptr::NonNull<[u8; SIZE]>) {
        let shard = self.shard(core);
        unsafe {
            // SAFETY: single-accessor shard (the pusher is the home core).
            (*shard.free.get()).push(ptr);
        }
        self.recycled.fetch_add(1, Ordering::Relaxed);
    }

    /// `(recycled, misses)` — K4's two counters and the ledger gauge.
    pub fn stats(&self) -> (usize, usize) {
        (
            self.recycled.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// Buffers sitting in a shard's free list right now (diagnostic).
    pub fn idle(&self, core: CoreId) -> usize {
        let shard = self.shard(core);
        unsafe { (*shard.free.get()).len() }
    }
}


/// A pooled buffer: RAII — returns to its home shard on the home core
/// (one push), frees to the allocator on a foreign core with a recycle
/// miss (FR-3.3/K4's foreign-core fallback). `Send`: output buffers cross
/// cores legally.
pub struct PooledBuf<const SIZE: usize> {
    ptr: std::ptr::NonNull<[u8; SIZE]>,
    home: CoreId,
    pool: Arc<BufPool<SIZE>>,
}

// SAFETY: the buffer is owned exclusively by the `PooledBuf` (one pointer,
// no aliasing) — it may move to another thread like any owned value, and a
// shared `&PooledBuf` only permits shared reads of that owned allocation
// (which is what makes it `Sync` as well: bpm's guards hold one and are
// asserted `Send + Sync` by the pool suite).
unsafe impl<const SIZE: usize> Send for PooledBuf<SIZE> {}
unsafe impl<const SIZE: usize> Sync for PooledBuf<SIZE> {}

impl<const SIZE: usize> PooledBuf<SIZE> {
    /// The buffer as bytes.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the pointer targets one live `SIZE`-byte allocation.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>().as_ptr(), SIZE) }
    }

    /// The buffer as mutable bytes (the owner is exclusive).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: exclusive ownership.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<u8>().as_mut(), SIZE) }
    }

    /// A future that completes when the buffer is dropped — the wire's
    /// write-completion shim (an owned buffer IS the completion signal).
    /// Unused in v1; kept so the `Send` buffer story has its hand-off
    /// primitive.
    pub fn poll_ceded(&mut self, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl<const SIZE: usize> std::ops::Deref for PooledBuf<SIZE> {
    type Target = [u8; SIZE];
    fn deref(&self) -> &[u8; SIZE] {
        // SAFETY: exclusive owned allocation of exactly SIZE bytes.
        unsafe { self.ptr.as_ref() }
    } // (the &mut-deref raw-pointer lint only fires on the slice forms above)
}

impl<const SIZE: usize> std::ops::DerefMut for PooledBuf<SIZE> {
    fn deref_mut(&mut self) -> &mut [u8; SIZE] {
        // SAFETY: exclusive owned allocation.
        unsafe { self.ptr.as_mut() }
    }
}

impl<const SIZE: usize> Drop for PooledBuf<SIZE> {
    fn drop(&mut self) {
        match current_core() {
            Some(core) if core == self.home => {
                // Home core: recycle (one plain push — no atomics).
                self.pool.push_home(self.home, self.ptr);
            }
            _ => {
                // Foreign (or undeclared) core: free to the allocator and
                // count the miss. No cross-core push — that would race the
                // home shard's single accessor.
                self.pool.misses.fetch_add(1, Ordering::Relaxed);
                // SAFETY: the box was created from this pointer at
                // acquire (or a prior foreign-drop reconstruction); the
                // buffer is exclusively owned here.
                unsafe { drop(Box::from_raw(self.ptr.as_ptr())) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    // K4, home half: acquire/drop on the same core recycles — the second
    // acquire reuses the SAME buffer (pointer identity), the recycled
    // counter advances, the miss counter does not.
    #[test]
    fn pool_recycle_same_core() {
        set_current_core(CoreId(0));
        let pool = BufPool::<64>::arced(2);
        let b1 = pool.acquire(CoreId(0)).expect("acquire");
        let addr1 = b1.as_slice().as_ptr();
        drop(b1);
        assert_eq!(pool.stats(), (1, 0), "one recycle, zero misses");
        let b2 = pool.acquire(CoreId(0)).expect("acquire again");
        assert_eq!(b2.as_slice().as_ptr(), addr1, "the recycled buffer is the same one");
        assert_eq!(pool.idle(CoreId(0)), 0, "the free list is empty again");
        drop(b2);
    }

    // K4, foreign half: a buffer moved to another core's thread and dropped
    // there frees to the allocator and counts a miss — never pushed to a
    // shard it does not own (the single-accessor invariant).
    #[test]
    fn pool_fallback_foreign_core() {
        set_current_core(CoreId(0));
        let pool = BufPool::<64>::arced(2);
        let b1 = pool.acquire(CoreId(0)).expect("acquire on core 0");
        let barrier = Arc::new(Barrier::new(2));
        let t_barrier = Arc::clone(&barrier);
        let moved = std::thread::spawn(move || {
            set_current_core(CoreId(1)); // a foreign core's thread
            t_barrier.wait();
            drop(b1); // dropped off-home: allocator fallback + miss
        });
        barrier.wait();
        moved.join().expect("the mover joins");
        assert_eq!(pool.stats(), (0, 1), "recycled 0, missed 1");
        assert_eq!(pool.idle(CoreId(0)), 0, "nothing was pushed to the foreign-owner shard");
    }

    // The single-accessor discipline is debug-asserted: acquiring a shard
    // while declared on another core trips the assert (debug builds).
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "shard access off the owning core")]
    fn shard_access_off_owner_core_asserts() {
        set_current_core(CoreId(1)); // declared elsewhere
        let pool = BufPool::<64>::arced(2);
        let _ = pool.acquire(CoreId(0)); // touching core 0's shard off-home
    }

    // Corner: buffers are zeroed at first acquire (fresh from the
    // allocator) and RETAIN their bytes across a recycle — recycle is a
    // fast path, not a clearing service (callers must not assume zeros).
    #[test]
    fn recycle_retains_bytes_callers_must_not_assume_zeros() {
        set_current_core(CoreId(0));
        let pool = BufPool::<16>::arced(1);
        {
            let mut b = pool.acquire(CoreId(0)).expect("acquire");
            b.as_mut_slice().fill(0xAB);
        }
        let b2 = pool.acquire(CoreId(0)).expect("recycled acquire");
        assert!(b2.as_slice().iter().all(|&b| b == 0xAB), "recycled bytes retained");
    }

    // Corner: the two-core pool's shards are independent — core 1's
    // recycle leaves core 0's free list untouched (and each shard is only
    // ever inspected by its owner).
    #[test]
    fn shards_are_independent() {
        set_current_core(CoreId(0));
        let pool = BufPool::<16>::arced(2);
        let _main_pool = Arc::clone(&pool); // kept past the thread's move
        {
            let _ = _main_pool.acquire(CoreId(0)).expect("core0 acquire");
        }
        assert_eq!(_main_pool.idle(CoreId(0)), 1, "core 0 recycled into its shard");

        let t_pool = Arc::clone(&pool);
        let other = std::thread::spawn(move || {
            set_current_core(CoreId(1));
            let b = t_pool.acquire(CoreId(1)).expect("core1 acquire");
            assert_eq!(pool.idle(CoreId(1)), 0, "core 1's shard starts empty");
            drop(b);
            assert_eq!(t_pool.idle(CoreId(1)), 1, "core 1 recycled into ITS shard");
        });
        other.join().expect("core 1 thread joins");

        // Back on core 0: our shard is untouched by core 1's activity.
        assert_eq!(_main_pool.idle(CoreId(0)), 1, "core 0's shard independent");
    }
}
