//! The waiting seam (access layer design §6.5, A12): notification, never
//! spinning. A waiter suspends and is woken when the thing it waits for
//! happens — the transaction ends, the last locker releases a key, or the
//! engine signals a speculative-insertion key.

use std::time::Instant;

use cascade_types::{LocalBoxFuture, OpCtx, TxnId};

/// The lock-manager key a wait or a row lock is registered under
/// (access-api C8): an opaque relation/id space plus opaque bytes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockKey {
    /// The id space (a relation's or index's id number).
    pub space: u64,
    /// The encoded key bytes (the access layer tags what follows).
    pub key: Vec<u8>,
}

/// What one wait is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitFor {
    /// Resolves when transaction `x` ends (commits or aborts) or when `x` is
    /// a sub-id rolled back to a savepoint.
    Txn(TxnId),
    /// Resolves when no live holder conflicts on the key any more.
    SharedLocks(LockKey),
    /// Resolves on `signal(key)` (a speculative insertion was aborted) or
    /// when the key's holder ends.
    Key(LockKey),
}

/// What one wait ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// The thing waited for happened; re-check the world.
    Resolved,
    /// The wait bound expired before resolution.
    TimedOut,
    /// The lock manager picked this transaction as the deadlock victim.
    Deadlock,
    /// A user-configured lock timeout interrupted the wait.
    LockTimeout,
}

/// The waiting seam, implemented by the lock manager — the one component
/// that sees every waiter and therefore the only one that can also see a
/// deadlock cycle. `wait` never spins: it parks the task and wakes it.
pub trait WaitSource: Send + Sync {
    /// Parks until `what` resolves, the deadline passes, or the lock manager
    /// aborts the wait. The returned future is `!Send` and polled on the
    /// waiting core.
    fn wait<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        waiter: TxnId,
        what: WaitFor,
        deadline: Option<Instant>,
    ) -> LocalBoxFuture<'a, Waited>;

    /// Wakes every waiter registered on `key` via [`WaitFor::Key`].
    fn signal(&self, key: &LockKey);
}
