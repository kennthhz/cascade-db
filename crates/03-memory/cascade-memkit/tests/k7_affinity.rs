//! K7 (memory-v1-tasks T6.1): thread-affinity and shareability assertions,
//! pinned at compile time. If a core-affine type ever gains `Send`/`Sync`
//! — or a shared type loses it — this file stops compiling and `cargo test`
//! fails (Rule 10: affinity is part of the contract).

use static_assertions::{assert_impl_all, assert_not_impl_any};

use cascade_memkit::arena::{ChunkPool, CoreArena};
use cascade_memkit::ledger::MemLedger;
use cascade_memkit::meter::MemMeter;
use cascade_memkit::pool::{BufPool, PooledBuf};
use cascade_memkit::view::MemSysView;

// Core-affine: never leave their owning core (Rule 10; design §6.1/§6.2).
// The arena is fully core-affine; the chunk pool may MOVE to a thread
// before use (it is Send) but must never be SHARED across threads
// (RefCell — !Sync is the load-bearing half of the pin).
assert_not_impl_any!(CoreArena<'static>: Send, Sync);
assert_not_impl_any!(ChunkPool: Sync);

// The buffer pool is shared (Arc from every core); buffers are Send so
// output may cross cores legally (review R2-M2) — the pool must never
// regress to an Rc-held, !Send design.
assert_impl_all!(BufPool<8192>: Send, Sync);
assert_impl_all!(PooledBuf<8192>: Send);

// Boot-time and observability artifacts live in the composition root and
// the sysview registry, which require Send + Sync.
assert_impl_all!(MemLedger: Send, Sync);
assert_impl_all!(MemSysView: Send, Sync);
assert_impl_all!(MemMeter: Send, Sync);
