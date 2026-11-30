//! The waiter list — the durable-LSN publication protocol (§5.4, Rule
//! 11): who is parked waiting for durability, and who gets woken when it
//! advances. Every park in the store registers here; every publish (and
//! every failure, and every drop) wakes through here. The protocol is
//! small and sync on purpose: it is the commit path's shared structure
//! the design model-checks with `loom` (behind the crate's `loom`
//! feature, `cargo test -p cascade-logstore --features loom`), and it is
//! the surface where a lost wakeup parks a committer forever — the
//! `flush_until` park's own laws (drop/fail ends the wait, coverage ends
//! it, and the own-staged law keeps an inline flusher from sleeping)
//! live with the CALLER; this type owns only registration and waking.

use std::task::Waker;

/// Waiters parked for a durability target, in registration order.
#[derive(Clone)]
pub struct WaiterList<L> {
    waiters: Vec<(L, Waker)>,
}

impl<L> WaiterList<L> {
    pub fn new() -> Self {
        WaiterList { waiters: Vec::new() }
    }

    /// Registers a waiter for `until`. The caller's park loop owns the
    /// re-check: a registered waiter is woken on the next advance and
    /// re-decides (its target may already be covered, or the scope may
    /// have failed or dropped).
    pub fn register(&mut self, until: L, waker: Waker) {
        self.waiters.push((until, waker));
    }

    /// Wakes EVERY waiter — the publish path (§5.4 item 4: advancing the
    /// durable LSN wakes the scope's waiters; each re-checks its own
    /// target against the new watermark). Returns how many were woken.
    /// A waiter registered after this call stays for the next advance —
    /// registration and waking are one atomic step under the store lock.
    pub fn wake_all(&mut self) -> usize {
        let n = self.waiters.len();
        for (_, w) in self.waiters.drain(..) {
            w.wake();
        }
        n
    }

    /// Wakes only waiters whose target is at or below `lsn` (a partial
    /// advance); the rest stay registered. Returns how many were woken.
    pub fn wake_through(&mut self, lsn: &L, is_covered: impl Fn(&L, &L) -> bool) -> usize {
        let mut n = 0;
        let mut kept = Vec::new();
        for (until, w) in self.waiters.drain(..) {
            if is_covered(&until, lsn) {
                w.wake();
                n += 1;
            } else {
                kept.push((until, w));
            }
        }
        self.waiters = kept;
        n
    }

    /// Takes every waiter out — the terminal paths (scope dropped,
    /// epoch failed): the loop head turns the wake into the error.
    pub fn take_all(&mut self) -> Vec<(L, Waker)> {
        std::mem::take(&mut self.waiters)
    }

    pub fn len(&self) -> usize {
        self.waiters.len()
    }

    pub fn is_empty(&self) -> bool {
        self.waiters.is_empty()
    }
}

impl<L> Default for WaiterList<L> {
    fn default() -> Self {
        Self::new()
    }
}
