//! Rule 11 (§5.4): the commit path's shared protocol is model-checked.
//! The protocol is [`WaiterList`] — registration against waking — and
//! the model explores EVERY interleaving of parkers registering against
//! publishers waking, asserting the invariant whose violation parks a
//! committer forever: **a registered waiter is either woken or still
//! registered — never vanished, and never woken twice.**
//!
//! Run explicitly: `cargo test -p cascade-logstore --features loom`.
#![cfg(feature = "loom")]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool as StdAtomicBool, Ordering as StdOrdering};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use cascade_logstore::pending::WaiterList;
use loom::sync::atomic::AtomicBool;
use loom::sync::{Arc, Mutex};

/// A `Waker` whose only act is setting a tracked flag — the test's
/// observable for "this waiter was woken". The data pointer is a
/// `loom::sync::Arc<AtomicBool>` handed over as an owned ref-count
/// (`Arc::into_raw`); the vtable maintains the count honestly.
fn waker_for(flag: Arc<AtomicBool>) -> Waker {
    unsafe fn clone_impl(p: *const ()) -> RawWaker {
        let a = Arc::from_raw(p as *const AtomicBool);
        let cloned = a.clone();
        std::mem::forget(a); // the waker's original ref stays owned
        RawWaker::new(Arc::into_raw(cloned) as *const (), &VTABLE)
    }
    unsafe fn wake_impl(p: *const ()) {
        Arc::from_raw(p as *const AtomicBool).store(true, StdOrdering::SeqCst);
    }
    unsafe fn wake_by_ref_impl(p: *const ()) {
        let a = Arc::from_raw(p as *const AtomicBool);
        a.store(true, StdOrdering::SeqCst);
        std::mem::forget(a);
    }
    unsafe fn drop_impl(p: *const ()) {
        drop(Arc::from_raw(p as *const AtomicBool));
    }
    static VTABLE: RawWakerVTable =
        RawWakerVTable::new(clone_impl, wake_impl, wake_by_ref_impl, drop_impl);
    unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(flag) as *const (), &VTABLE)) }
}

/// The invariant, explored: two parkers register; one publisher wakes.
/// Whichever order the interleaving picks, each parker's flag ends set
/// XOR its registration still in the list — registration is never lost,
/// and a woken waiter is never left registered (no double wake).
#[test]
fn register_versus_wake_all_loses_neither() {
    loom::model(|| {
        let list = Arc::new(Mutex::new(WaiterList::<u64>::new()));
        let flags: Vec<Arc<AtomicBool>> =
            (0..2).map(|_| Arc::new(AtomicBool::new(false))).collect();

        let mut parkers = Vec::new();
        for p in 0..2usize {
            let list = Arc::clone(&list);
            let flag = Arc::clone(&flags[p]);
            parkers.push(loom::thread::spawn(move || {
                list.lock().unwrap().register(p as u64, waker_for(flag));
            }));
        }
        let publisher = {
            let list = Arc::clone(&list);
            loom::thread::spawn(move || {
                list.lock().unwrap().wake_all();
            })
        };
        for h in parkers {
            h.join().expect("parker joins");
        }
        publisher.join().expect("publisher joins");

        let list = list.lock().unwrap();
        let woken = flags.iter().filter(|f| f.load(StdOrdering::SeqCst)).count();
        assert_eq!(
            woken + list.len(),
            2,
            "each waiter is woken XOR still registered (list holds {:?} targets)",
            list.len()
        );
    });
}

/// The publish-vs-republish sequence: a waiter left registered by the
/// first advance (its target above the watermark) is woken by the
/// second — and a second `wake_all` after an empty list is a no-op.
#[test]
fn wake_all_is_repeatable_and_wakes_exactly_the_registered() {
    loom::model(|| {
        let list = Arc::new(Mutex::new(WaiterList::<u64>::new()));
        let flag = Arc::new(AtomicBool::new(false));

        let parker = {
            let list = Arc::clone(&list);
            let flag = Arc::clone(&flag);
            loom::thread::spawn(move || {
                list.lock().unwrap().register(10, waker_for(flag));
            })
        };
        let publisher = {
            let list = Arc::clone(&list);
            loom::thread::spawn(move || {
                let mut l = list.lock().unwrap();
                let first = l.wake_all();
                let second = l.wake_all();
                (first, second)
            })
        };
        parker.join().expect("parker joins");
        let (first, second) = publisher.join().expect("publisher joins");
        // first + second wakes, plus whatever stayed registered: exactly
        // one waiter, accounted for either way.
        let still = list.lock().unwrap().len();
        assert!(
            (first == 1 && second == 0 && still == 0)
                || (first == 0 && second == 0 && still == 1),
            "first={first} second={second} still={still}"
        );
    });
}

/// `wake_through` (the partial-advance shape §5.4 allows): a waiter
/// whose target is above the watermark stays registered through it, and
/// is woken when the watermark reaches its target. Deterministic — the
/// interesting interleavings above already cover the concurrent shape.
#[test]
fn wake_through_wakes_only_covered_targets() {
    // The flags outlive every waker (they are stack locals of this
    // test), and the waker's drop is a no-op — the raw pointer is a
    // plain borrow, valid for the list's whole life here.
    let mut list = WaiterList::<u64>::new();
    let woken_low = StdAtomicBool::new(false);
    let woken_high = StdAtomicBool::new(false);

    fn flag_waker(flag: &StdAtomicBool) -> Waker {
        static VTABLE: RawWakerVTable = RawWakerVTable::new(
            |p| RawWaker::new(p, &VTABLE),
            |p| unsafe { &*(p as *const StdAtomicBool) }.store(true, StdOrdering::Relaxed),
            |p| unsafe { &*(p as *const StdAtomicBool) }.store(true, StdOrdering::Relaxed),
            |_p| {},
        );
        unsafe {
            Waker::from_raw(RawWaker::new(
                flag as *const StdAtomicBool as *const (),
                &VTABLE,
            ))
        }
    }

    list.register(5, flag_waker(&woken_low));
    list.register(10, flag_waker(&woken_high));
    assert_eq!(list.wake_through(&7, |until, lsn| *until <= *lsn), 1);
    assert!(woken_low.load(StdOrdering::Relaxed));
    assert!(!woken_high.load(StdOrdering::Relaxed));
    assert_eq!(list.len(), 1, "the uncovered waiter stays registered");
    assert_eq!(list.wake_through(&10, |until, lsn| *until <= *lsn), 1);
    assert!(woken_high.load(StdOrdering::Relaxed));
    assert!(list.is_empty());
}
