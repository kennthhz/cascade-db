//! [`ScriptedWorld`] (feature `fake`): the conformance suites' transaction
//! rig (access-api R-T9) — the same [`WorldCore`] machinery as the
//! [`SharedWorld`], wrapped with the knobs the suites need: scripted
//! statuses for ids this world never began, deadlock and lock-timeout
//! injection on a waiter's next wait, a manually pinned closed timestamp,
//! and a wait bound. Single-threaded by convention (the suites interleave
//! two transactions as futures on one thread).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use cascade_types::{Hlc, LocalBoxFuture, OpCtx, ScopeId, TxnId};

use crate::ctx::{Isolation, TxnCtx};
use crate::snapshot::{TxnStatus, VisibilitySource};
use crate::wait::{WaitFor, Waited, WaitSource};
use crate::world::{Savepoint, SharedWorld, WorldError};

/// The suites' transaction world. See the crate root for the world law:
/// `Send + Sync`, contexts `!Send`.
pub struct ScriptedWorld {
    world: Arc<SharedWorld>,
    overrides: Mutex<HashMap<TxnId, TxnStatus>>,
    deadlock: Mutex<HashSet<TxnId>>,
    lock_timeout: Mutex<HashSet<TxnId>>,
    self_ref: Mutex<Option<Arc<ScriptedWorld>>>,
}

impl ScriptedWorld {
    /// A fresh scripted world for `scope`.
    pub fn new(scope: ScopeId) -> Arc<Self> {
        let world = Arc::new(ScriptedWorld {
            world: SharedWorld::new(scope),
            overrides: Mutex::new(HashMap::new()),
            deadlock: Mutex::new(HashSet::new()),
            lock_timeout: Mutex::new(HashSet::new()),
            self_ref: Mutex::new(None),
        });
        *world.self_ref.lock().expect("self ref lock") = Some(Arc::clone(&world));
        world
    }

    fn as_service(&self) -> Arc<ScriptedWorld> {
        Arc::clone(
            self.self_ref
                .lock()
                .expect("self ref lock")
                .as_ref()
                .expect("scripted world holds its own Arc"),
        )
    }

    /// Begins a transaction whose status source and waiting seam are this
    /// world's (override-aware), over the shared core.
    pub fn begin(self: &Arc<Self>, iso: Isolation) -> TxnCtx {
        self.world.begin_with(iso, self.as_service(), self.as_service())
    }

    /// Commits (delegates to the core).
    pub async fn commit(self: &Arc<Self>, txn: TxnCtx) -> Result<Hlc, WorldError> {
        self.world.commit(txn).await
    }

    /// Aborts (delegates to the core).
    pub fn abort(self: &Arc<Self>, txn: TxnCtx) {
        self.world.abort(txn)
    }

    /// Opens a savepoint (delegates to the core).
    pub fn savepoint(&self, txn: &TxnCtx) -> Savepoint {
        self.world.savepoint(txn)
    }

    /// Rolls back to a savepoint (delegates to the core).
    pub fn rollback_to(self: &Arc<Self>, txn: &mut TxnCtx, sp: Savepoint) {
        self.world.rollback_to(txn, sp)
    }

    /// Scripts a status for `xid`: every visibility resolution of a word
    /// naming this id reports exactly this status, whether or not the world
    /// ever began the transaction. This is how the suites stage other
    /// transactions' outcomes.
    pub fn script_status(&self, xid: TxnId, status: TxnStatus) {
        self.overrides
            .lock()
            .expect("overrides lock")
            .insert(xid, status);
    }

    /// The next wait started by `waiter` ends immediately in `Deadlock` (the
    /// lock manager picked it as the victim). One shot.
    pub fn inject_deadlock(&self, waiter: TxnId) {
        self.deadlock.lock().expect("deadlock lock").insert(waiter);
    }

    /// The next wait started by `waiter` ends immediately in `LockTimeout`.
    /// One shot.
    pub fn inject_lock_timeout(&self, waiter: TxnId) {
        self.lock_timeout.lock().expect("lock timeout lock").insert(waiter);
    }

    /// Pins the closed timestamp (suite control over what new snapshots see).
    pub fn set_closed_ts(&self, ts: Hlc) {
        self.world.set_closed_ts(ts)
    }

    /// Bumps the ownership epoch (fencing every live context).
    pub fn bump_epoch(&self) {
        self.world.bump_epoch()
    }

    /// Bounds every later wait.
    pub fn set_wait_bound(&self, d: Option<std::time::Duration>) {
        self.world.set_wait_bound(d)
    }

    /// Registers the end-of-transaction observer (R-T9: "an end-of-
    /// transaction hook the fake can observe").
    pub fn register_on_end(&self, f: Box<dyn Fn(TxnId, bool) + Send + Sync>) {
        self.world.register_on_end(f)
    }

    /// The current ownership epoch.
    pub fn epoch(&self) -> cascade_types::Epoch {
        self.world.epoch()
    }

    /// The current closed timestamp.
    pub fn closed_ts(&self) -> Hlc {
        self.world.closed_ts()
    }
}

impl VisibilitySource for ScriptedWorld {
    fn status(&self, xid: TxnId) -> TxnStatus {
        if let Some(s) = self.overrides.lock().expect("overrides lock").get(&xid) {
            return *s;
        }
        self.world.status_of(xid)
    }
}

impl WaitSource for ScriptedWorld {
    fn wait<'a>(
        &'a self,
        ctx: &'a OpCtx<'_>,
        waiter: TxnId,
        what: WaitFor,
        deadline: Option<std::time::Instant>,
    ) -> LocalBoxFuture<'a, Waited> {
        // One-shot injections win over the real wait.
        if self.deadlock.lock().expect("deadlock lock").remove(&waiter) {
            return Box::pin(std::future::ready(Waited::Deadlock));
        }
        if self.lock_timeout.lock().expect("lock timeout lock").remove(&waiter) {
            return Box::pin(std::future::ready(Waited::LockTimeout));
        }
        self.world.core.wait(ctx, waiter, what, deadline)
    }

    fn signal(&self, key: &crate::wait::LockKey) {
        self.world.core.signal(key)
    }
}
