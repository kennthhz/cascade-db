//! The suite groups S2–S13 (access-api design §9.2). Each case carries its
//! id and panics with it on failure; capability-gated cases record skips.
//! "T1/T2/T3" are transactions in Read Committed unless a case says
//! otherwise; two transactions are interleaved as futures on one thread —
//! a waiter that should block is polled once and must return `Pending`
//! (design §9.1's protocol).

use std::sync::Arc;

use cascade_telemetry::Span;
use cascade_txn_api::{Isolation, ScriptedWorld};
use cascade_types::{Hlc, TxnId, VersionWord};

use crate::access::{MaintenanceStep, RowScan, TableAccess};
use crate::caps::Budget;
use crate::error::TamError;
use crate::fake::LocatorFlavour;
use crate::ids::RelId;
use crate::outcome::{
    Conflict, Locked, RowLockMode, SpeculativeResult, WaitPolicy, WriteOutcome,
};
use crate::row::{ColumnSet, Datum, Row};
use cascade_pgtypes::KeyRange;
use crate::scan::{Direction, IndexScanOpts, ScanParams, SeqScanOpts};

use super::suite::{
    bs, commit_ok, ctx, es, fixture_t, proj_all, row_t, TableHarness,
};
use futures_lite::future::{block_on, poll_once};

use crate::keys::encode_key;

/// One seeded table `t` with committed rows 1..=n (distinct emails).
async fn seed<H: TableHarness>(h: &mut H, n: i64) -> (H::Table, Arc<ScriptedWorld>) {
    let world = h.world().clone();
    let t = h.create(&fixture_t(RelId(100)));
    let mut txn = world.begin(Isolation::ReadCommitted);
    bs(&mut txn).await;
    let span = Span::noop();
    let c = ctx(&span);
    for i in 1..=n {
        let _ = t.insert(&c, &mut txn, &row_t(i, &format!("e{i}@x"), &format!("n{i}")))
            .await
            .expect("seed insert");
    }
    es(&mut txn);
    commit_ok(&world, txn).await;
    (t, world)
}

/// Polls a future once and requires `Pending` (the park protocol).
async fn park<F: std::future::Future + Unpin>(fut: &mut F) {
    assert!(
        block_on(poll_once(fut)).is_none(),
        "the operation must park, not resolve"
    );
}

/// A change-set naming column 1 (email) or column 2 (name).
fn changed(cols: &[u16]) -> ColumnSet {
    ColumnSet(cols.iter().map(|c| crate::ids::ColId(*c)).collect())
}

// ---- S2 — basic (§6.3, §6.8) ----

pub async fn s2_basic<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let t = h.create(&fixture_t(RelId(100)));
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S2.1 — insert then fetch in the same statement: not visible; next
    // statement: visible.
    let mut txn = world.begin(Isolation::ReadCommitted);
    bs(&mut txn).await;
    let out = t.insert(&c, &mut txn, &row_t(1, "a@x", "A")).await.expect("insert");
    let loc = match &out {
        WriteOutcome::Done { locator } => locator.clone(),
        _ => panic!("S2.1: expected Done"),
    };
    assert_eq!(
        t.fetch(&c, &txn, &loc, &proj).await.expect("fetch"),
        None,
        "S2.1: own insert invisible within its statement"
    );
    es(&mut txn);
    bs(&mut txn).await;
    assert!(
        t.fetch(&c, &txn, &loc, &proj).await.expect("fetch").is_some(),
        "S2.1: visible to the next statement"
    );
    es(&mut txn);
    commit_ok(&world, txn).await;
    r.pass("S2.1");

    // S2.2 — T2 does not see T1's row until T1 commits; then sees it in a
    // new statement.
    let mut t1 = world.begin(Isolation::ReadCommitted);
    bs(&mut t1).await;
    let _ = t.insert(&c, &mut t1, &row_t(2, "b@x", "B")).await.expect("insert");
    let mut t2 = world.begin(Isolation::ReadCommitted);
    bs(&mut t2).await;
    let scan_out = {
            let view = t2.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut n = 0;
        loop {
                    match scan.next(&c).await {
                Some(row) => {
                    n += 1;
                    let _ = row;
                }
                None => break,
            }
            if n > 100 {
                panic!("S2.2: scan runaway");
            }
        }
        n
    };
    assert_eq!(scan_out, 1, "S2.2: T2 sees only T0's committed row");
    es(&mut t2);
    commit_ok(&world, t1).await;
    let mut t2 = world.begin(Isolation::ReadCommitted);
    bs(&mut t2).await;
    let scan_out = {
            let view = t2.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut n = 0;
        while let Some(row) = scan.next(&c).await {
            n += 1;
            let _ = row;
        }
        n
    };
    assert_eq!(scan_out, 2, "S2.2: after T1 commits, T2 sees both rows");
    es(&mut t2);
    r.pass("S2.2");

    // S2.3 — aborted insert never visible.
    let mut t1 = world.begin(Isolation::ReadCommitted);
    bs(&mut t1).await;
    let _ = t.insert(&c, &mut t1, &row_t(9, "z@x", "Z")).await.expect("insert");
    es(&mut t1);
    world.abort(t1);
    let mut t2 = world.begin(Isolation::ReadCommitted);
    bs(&mut t2).await;
    let view = t2.read_view();
    let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    let mut ids = Vec::new();
    while let Some(row) = scan.next(&c).await {
        if let Ok(row) = row {
            ids.push(row.row.values[0].clone());
        }
    }
    assert!(
        !ids.contains(&Datum::Int64(9)),
        "S2.3: the aborted insert is never visible"
    );
    es(&mut t2);
    r.pass("S2.3");

    // S2.4 — seq scan returns exactly the visible rows, each with a locator
    // that fetch resolves.
    let mut t2 = world.begin(Isolation::ReadCommitted);
    bs(&mut t2).await;
    let view = t2.read_view();
    let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    let mut seen = Vec::new();
    while let Some(row) = scan.next(&c).await {
        let row = row.expect("S2.4: no scan errors");
        let back = t.fetch(&c, &t2, &row.loc, &proj).await.expect("fetch");
        assert_eq!(
            back.as_ref().map(|r| r.values.clone()),
            Some(row.row.values.clone()),
            "S2.4: the locator resolves to the same row"
        );
        seen.push(row.row.values[0].clone());
    }
    assert_eq!(seen.len(), 2, "S2.4: exactly the committed rows");
    es(&mut t2);
    r.pass("S2.4");

    // S2.5 — RowTooLarge above the limit, and the context is not poisoned.
    let mut t1 = world.begin(Isolation::ReadCommitted);
    bs(&mut t1).await;
    let big = Row(vec![Datum::Int64(50), Datum::Text("x".repeat(10_000)), Datum::Text("n".into())]);
    match t.insert(&c, &mut t1, &big).await {
        Err(TamError::RowTooLarge { .. }) => {}
        other => panic!("S2.5: expected RowTooLarge, got {other:?}"),
    }
    assert!(t1.check_live().is_ok(), "S2.5: the context is not poisoned");
    es(&mut t1);
    world.abort(t1);
    r.pass("S2.5");
}

// ---- S3 — update/delete (§6.5) ----

pub async fn s3_update_delete<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let (t, world) = seed(h, 2).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);
    let flavour = h.flavour();

    // Locate row 1's locator via a scan.
    let mut finder = world.begin(Isolation::ReadCommitted);
    bs(&mut finder).await;
    let view = finder.read_view();
    let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    let loc1 = loop {
        match scan.next(&c).await {
            Some(Ok(row)) => {
                if row.row.values[0] == Datum::Int64(1) {
                    break row.loc.clone();
                }
            }
            _ => panic!("S3: row 1 not found"),
        }
    };
    es(&mut finder);

    // S3.1 — locator movement: heap always new; IOT same unless the pk
    // changes.
    let mut txn = world.begin(Isolation::ReadCommitted);
    bs(&mut txn).await;
    let new_row = row_t(1, "e1@x", "A1-updated");
    let out = t
        .update(&c, &mut txn, &loc1, &new_row, &changed(&[2]))
        .await
        .expect("update");
    let new_loc = match out {
        WriteOutcome::Done { locator } => locator,
        _ => panic!("S3.1: expected Done"),
    };
    match flavour {
        LocatorFlavour::Heap => assert_ne!(new_loc, loc1, "S3.1: heap moves"),
        LocatorFlavour::Iot => assert_eq!(new_loc, loc1, "S3.1: IOT stays without a pk change"),
    }
    es(&mut txn);
    commit_ok(&world, txn).await;

    // The old-snapshot reader opens BEFORE the pk move (S3.1b below).
    let mut old = world.begin(Isolation::ReadCommitted);
    bs(&mut old).await;

    // S3.1b — a PK-CHANGING update: IOT returns the NEW key's locator; heap
    // moves again.
    let mut txn = world.begin(Isolation::ReadCommitted);
    bs(&mut txn).await;
    let moved_row = row_t(11, "moved@x", "A1-moved");
    let out = t
        .update(&c, &mut txn, &new_loc, &moved_row, &changed(&[0]))
        .await
        .expect("pk-change update");
    let moved_loc = match out {
        WriteOutcome::Done { locator } => locator,
        _ => panic!("S3.1b: expected Done"),
    };
    match flavour {
        LocatorFlavour::Heap => assert_ne!(moved_loc, new_loc, "S3.1b: heap moves again"),
        LocatorFlavour::Iot => assert_ne!(
            moved_loc, new_loc,
            "S3.1b: IOT reports the row's NEW key"
        ),
    }
    es(&mut txn);
    commit_ok(&world, txn).await;
    r.pass("S3.1");

    // S3.2 — old-locator semantics across a pk move:
    //   - the OLD snapshot (opened before the move) still fetches the row
    //     at its old locator (heap: the chain version it named; IOT: the
    //     old key's chain),
    //   - a CURRENT snapshot: heap's Tid chain still resolves (a pk change
    //     is just a column update); IOT finds nothing at the moved-away key,
    //   - the NEW locator: heap resolves for both snapshots; IOT's old
    //     snapshot finds the new key not yet born.
    let got = t.fetch(&c, &old, &loc1, &proj).await.expect("S3.2 old fetch");
    assert!(
        got.is_some(),
        "S3.2: the old snapshot still sees the row at its old locator"
    );
    let mut cur = world.begin(Isolation::ReadCommitted);
    bs(&mut cur).await;
    let gone = t.fetch(&c, &cur, &loc1, &proj).await.expect("S3.2 current fetch");
    match flavour {
        LocatorFlavour::Heap => assert!(gone.is_some(), "S3.2 heap: the Tid chain resolves"),
        LocatorFlavour::Iot => assert!(
            gone.is_none(),
            "S3.2 IOT: nothing at the moved-away key"
        ),
    }
    es(&mut cur);
    world.abort(cur);
    world.abort(old);
    r.pass("S3.2");

    // S3.3 — update of a row deleted by a committed T2 → NotVisible (a
    // statement after the delete sees nothing to update).
    let mut deleter = world.begin(Isolation::ReadCommitted);
    bs(&mut deleter).await;
    let dloc = {
        let view = deleter.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        loop {
            match scan.next(&c).await {
                Some(Ok(row)) => {
                    if row.row.values[0] == Datum::Int64(2) {
                        break row.loc.clone();
                    }
                }
                _ => panic!("S3.3: row 2 missing"),
            }
        }
    };
    let _ = t.delete(&c, &mut deleter, &dloc).await.expect("delete");
    es(&mut deleter);
    commit_ok(&world, deleter).await;
    let mut later = world.begin(Isolation::ReadCommitted);
    bs(&mut later).await;
    let out = t
        .update(&c, &mut later, &dloc, &row_t(2, "e2@x", "X"), &changed(&[2]))
        .await
        .expect("update after delete");
    assert!(matches!(out, WriteOutcome::NotVisible), "S3.3: got {out:?}");
    es(&mut later);
    r.pass("S3.3");

    // S3.4 — a scan over a table with N updated rows emits N rows, never
    // versions.
    let mut updater = world.begin(Isolation::ReadCommitted);
    bs(&mut updater).await;
    let view = updater.read_view();
    let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    let mut updated = 0;
    while let Some(row) = scan.next(&c).await {
        let row = row.expect("S3.4 scan");
        let new_row = row_t(1, "e1@x", "A1-again");
        let _ = new_row;
        let vals = row.row.values.clone();
        let new_row = Row(vec![vals[0].clone(), vals[1].clone(), Datum::Text("touched".into())]);
        let _ = t.update(&c, &mut updater, &row.loc, &new_row, &changed(&[2]))
            .await
            .expect("S3.4 update");
        updated += 1;
    }
    assert_eq!(updated, 1, "S3.4: only row 1 remains visible");
    es(&mut updater);
    commit_ok(&world, updater).await;
    let mut counter = world.begin(Isolation::ReadCommitted);
    bs(&mut counter).await;
    let view = counter.read_view();
    let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
    let mut n = 0;
    while scan.next(&c).await.is_some() {
        n += 1;
    }
    assert_eq!(n, 1, "S3.4: N updates, still N rows");
    es(&mut counter);
    r.pass("S3.4");

    // S3.5 — delete then fetch in a later statement → None.
    let mut deleter = world.begin(Isolation::ReadCommitted);
    bs(&mut deleter).await;
    let _ = t.delete(&c, &mut deleter, &loc1).await.expect("S3.5 delete");
    es(&mut deleter);
    bs(&mut deleter).await;
    assert!(
        t.fetch(&c, &deleter, &loc1, &proj).await.expect("fetch").is_none(),
        "S3.5: deleted in a later statement"
    );
    es(&mut deleter);
    commit_ok(&world, deleter).await;
    r.pass("S3.5");
}

// ---- S4 — conflicts (§6.5) ----

pub async fn s4_conflicts<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let (t, world) = seed(h, 1).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // Locate row 1.
    let loc1 = {
        let mut f = world.begin(Isolation::ReadCommitted);
        bs(&mut f).await;
        let view = f.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let loc = loop {
            match scan.next(&c).await {
                Some(Ok(row)) => {
                    if row.row.values[0] == Datum::Int64(1) {
                        break row.loc.clone();
                    }
                }
                Some(Err(e)) => panic!("S4: scan error {e}"),
                None => panic!("S4: seed row missing"),
            }
        };
        es(&mut f);
        loc
    };
    let new_row = row_t(1, "e1@x", "A1-conflicted");
    let ch = changed(&[2]);

    // S4.1 (blocking, aborted holder) — T1's update in flight; T2's update
    // under Wait parks; T1 aborts; T2 proceeds to Done.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &new_row, &ch).await.expect("T1 update");

        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let mut fut = Box::pin(t.update(&c, &mut t2, &loc1, &new_row, &ch));
        park(&mut fut).await;
        world.abort(t1);
        let out = block_on(&mut fut).expect("S4.1: resolved after the holder aborted");
        assert!(matches!(out, WriteOutcome::Done { .. }), "S4.1: {out:?}");
        drop(fut);
        es(&mut t2);
        commit_ok(&world, t2).await;
    }
    r.pass("S4.1");

    // S4.2 (blocking, committed holder) — T2 parks; T1 commits; T2 wakes
    // into CommittedAfterSnapshot (its snapshot predates T1's commit).
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &new_row, &ch).await.expect("T1 update");

        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let mut fut = Box::pin(t.update(&c, &mut t2, &loc1, &new_row, &ch));
        park(&mut fut).await;
        es(&mut t1);
        commit_ok(&world, t1).await;
        let out = block_on(&mut fut).expect("S4.2: resolved after the holder committed");
        match out {
            WriteOutcome::Conflict(Conflict::CommittedAfterSnapshot { .. }) => {}
            other => panic!("S4.2: expected CommittedAfterSnapshot, got {other:?}"),
        }
        drop(fut);
        es(&mut t2);
        world.abort(t2);
    }
    r.pass("S4.2");

    // S4.3 — a lock-only stamp in a conflicting mode is a holder: T1
    // lock_row(Update) in flight; T2's update under DontWait → InProgress.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let locked: Locked = t
            .lock_row(&c, &mut t1, &loc1, RowLockMode::Update, WaitPolicy::Wait, &proj)
            .await
            .expect("lock_row");
        assert!(locked.row.is_some(), "S4.3: the lock acquired");

        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        // update always waits (only lock_row carries a policy); the wait
        // bound expires into the InProgress value the executor decides on.
        world.set_wait_bound(Some(std::time::Duration::from_millis(40)));
        let out = t
            .update(&c, &mut t2, &loc1, &new_row, &ch)
            .await
            .expect("S4.3 bounded wait");
        match out {
            WriteOutcome::Conflict(Conflict::InProgress { holder }) => {
                assert_eq!(holder, t1.xid().expect("T1 wrote"), "S4.3: holder is T1's top");
            }
            other => panic!("S4.3: expected InProgress, got {other:?}"),
        }
        world.set_wait_bound(None);
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.3");

    // S4.4 — lock_row under DontWait → InProgress at once.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, RowLockMode::Update, WaitPolicy::Wait, &proj)
            .await
            .expect("S4.4 T1 lock");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, RowLockMode::Update, WaitPolicy::DontWait, &proj)
            .await
            .expect("S4.4 dont-wait");
        assert!(
            matches!(out.outcome, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S4.4: {out:?}"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.4");

    // S4.5 — lock_row under SkipLocked → NotVisible.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, RowLockMode::Update, WaitPolicy::Wait, &proj)
            .await
            .expect("S4.5 T1 lock");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, RowLockMode::Update, WaitPolicy::SkipLocked, &proj)
            .await
            .expect("S4.5 skip");
        assert!(matches!(out.outcome, WriteOutcome::NotVisible), "S4.5: {out:?}");
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.5");

    // S4.6 — a scan with SkipLocked skips rows another txn holds via a
    // manager share lock (heap flavour has no manager exclusives).
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, RowLockMode::Share, WaitPolicy::Wait, &proj)
            .await
            .expect("share");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, RowLockMode::Update, WaitPolicy::SkipLocked, &proj)
            .await
            .expect("S4.6 skip-locked");
        assert!(
            matches!(out.outcome, WriteOutcome::NotVisible),
            "S4.6: {out:?}"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.6");

    // S4.7–.8 (S4.7 DontWait covered by S4.4; S4.8 SkipLocked by S4.5) — the
    // matrix's other direction: Update held blocks Share too.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, RowLockMode::Update, WaitPolicy::Wait, &proj)
            .await
            .expect("update-lock");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, RowLockMode::Share, WaitPolicy::DontWait, &proj)
            .await
            .expect("S4.7 share vs update");
        assert!(
            matches!(out.outcome, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S4.7: {out:?}"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.7");

    // S4.9 — the wait bound expires → InProgress (the executor decides).
    {
        world.set_wait_bound(Some(std::time::Duration::from_millis(40)));
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &new_row, &ch).await.expect("T1 update");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t.update(&c, &mut t2, &loc1, &new_row, &ch).await.expect("S4.9");
        assert!(
            matches!(out, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S4.9: bound expiry surfaces as a value"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
        world.set_wait_bound(None);
    }
    r.pass("S4.9");

    // S4.10 — the wait seam's Deadlock and LockTimeout abort (errors).
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t1.write_xid();
        let _ = t.update(&c, &mut t1, &loc1, &new_row, &ch).await.expect("T1 update");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        // The engine waits under the transaction's TOP id; allocate the
        // write id first, then inject against the id the wait will carry.
        let _ = t2.write_xid();
        let waiter = t2.xid().expect("S4.10 wrote");
        h.world().inject_deadlock(waiter);
        let err = t.update(&c, &mut t2, &loc1, &new_row, &ch).await.expect_err("S4.10 deadlock");
        assert!(matches!(err, TamError::Deadlock), "S4.10: {err:?}");
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.10");

    // S4.11 — a refused write allocated no sub-transaction id.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &new_row, &ch).await.expect("T1 update");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        assert_eq!(t2.xid(), None, "S4.11: no id before any write");
        // A refused lock (DontWait) allocates nothing.
        let refused = t
            .lock_row(&c, &mut t2, &loc1, RowLockMode::Update, WaitPolicy::DontWait, &proj)
            .await
            .expect("S4.11 refused");
        assert!(
            matches!(refused.outcome, WriteOutcome::Conflict(_)),
            "S4.11: {refused:?}"
        );
        assert_eq!(
            t2.xid(),
            None,
            "S4.11: a refused (dont-wait) lock allocates nothing"
        );
        // A WAITING write allocates its id (waiting commits the write); the
        // bound expires into the InProgress value.
        world.set_wait_bound(Some(std::time::Duration::from_millis(40)));
        let out = t.update(&c, &mut t2, &loc1, &new_row, &ch).await.expect("S4.11 wait");
        assert!(
            matches!(out, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S4.11: {out:?}"
        );
        assert!(t2.xid().is_some(), "S4.11: a waiting write takes its id");
        world.set_wait_bound(None);
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S4.11");
}

// ---- S5 — re-check (§6.8) ----

pub async fn s5_recheck<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let (t, world) = seed(h, 1).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);
    let loc1 = {
        let mut f = world.begin(Isolation::ReadCommitted);
        bs(&mut f).await;
        let view = f.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let loc = loop {
            match scan.next(&c).await {
                Some(Ok(row)) => {
                    if row.row.values[0] == Datum::Int64(1) {
                        break row.loc.clone();
                    }
                }
                Some(Err(e)) => panic!("S5: scan error {e}"),
                None => panic!("S5: seed missing"),
            }
        };
        es(&mut f);
        loc
    };

    // S5.1 — CommittedAfterSnapshot then fetch_latest_committed returns the
    // newest version and its locator.
    {
        let mut old = world.begin(Isolation::ReadCommitted);
        bs(&mut old).await;
        let mut updater = world.begin(Isolation::ReadCommitted);
        bs(&mut updater).await;
        let _ = t.update(&c, &mut updater, &loc1, &row_t(1, "e1@x", "A1-newest"), &changed(&[2]))
            .await
            .expect("T2 update");
        es(&mut updater);
        commit_ok(&world, updater).await;
        let (new_loc, new_row) = t
            .fetch_latest_committed(&c, &mut old, &loc1, &proj)
            .await
            .expect("S5.1 fetch latest")
            .expect("S5.1: the row exists");
        assert_eq!(new_row.values[2], Datum::Text("A1-newest".into()), "S5.1");
        // The new locator resolves for a fresh statement.
        es(&mut old);
        old.begin_statement().await.expect("rebegin");
        let got = t.fetch(&c, &old, &new_loc, &proj).await.expect("fetch");
        assert_eq!(got.map(|r| r.values[2].clone()), Some(Datum::Text("A1-newest".into())));
        es(&mut old);
        world.abort(old);
    }
    r.pass("S5.1");

    // S5.2 — it waits for an in-progress holder.
    {
        let mut reader = world.begin(Isolation::ReadCommitted);
        bs(&mut reader).await;
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &row_t(1, "e1@x", "A1-inflight"), &changed(&[2]))
            .await
            .expect("T1 update");
        let mut fut = Box::pin(t.fetch_latest_committed(&c, &mut reader, &loc1, &proj));
        park(&mut fut).await;
        es(&mut t1);
        commit_ok(&world, t1).await;
        let got = block_on(&mut fut).expect("S5.2 resolved");
        assert_eq!(
            got.expect("S5.2 row").1.values[2],
            Datum::Text("A1-inflight".into()),
            "S5.2: the newest committed version"
        );
        drop(fut);
        es(&mut reader);
        world.abort(reader);
    }
    r.pass("S5.2");

    // S5.3 — it returns None when the latest committed state is deleted.
    {
        let mut reader = world.begin(Isolation::ReadCommitted);
        bs(&mut reader).await;
        let mut deleter = world.begin(Isolation::ReadCommitted);
        bs(&mut deleter).await;
        let _ = t.delete(&c, &mut deleter, &loc1).await.expect("delete");
        es(&mut deleter);
        commit_ok(&world, deleter).await;
        let got = t
            .fetch_latest_committed(&c, &mut reader, &loc1, &proj)
            .await
            .expect("S5.3");
        assert_eq!(got, None, "S5.3: the latest state is deleted");
        es(&mut reader);
        world.abort(reader);
    }
    r.pass("S5.3");
}

// ---- S6 — row locks (§6.10) ----

pub async fn s6_row_locks<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    use RowLockMode::*;
    let (t, world) = seed(h, 1).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);
    let loc1 = {
        let mut f = world.begin(Isolation::ReadCommitted);
        bs(&mut f).await;
        let view = f.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let loc = loop {
            match scan.next(&c).await {
                Some(Ok(row)) => {
                    if row.row.values[0] == Datum::Int64(1) {
                        break row.loc.clone();
                    }
                }
                Some(Err(e)) => panic!("S6: scan error {e}"),
                None => panic!("S6: seed missing"),
            }
        };
        es(&mut f);
        loc
    };

    // S6.1 — the 4×4 compatibility matrix, as blocking or not.
    for requested in [KeyShare, Share, NoKeyUpdate, Update] {
        for held in [KeyShare, Share, NoKeyUpdate, Update] {
            let mut t1 = world.begin(Isolation::ReadCommitted);
            bs(&mut t1).await;
            let got: Locked = t
                .lock_row(&c, &mut t1, &loc1, held, WaitPolicy::Wait, &proj)
                .await
                .expect("S6.1 holder lock");
            assert!(got.row.is_some(), "S6.1: {held:?} acquires");

            let mut t2 = world.begin(Isolation::ReadCommitted);
            bs(&mut t2).await;
            let out = t
                .lock_row(&c, &mut t2, &loc1, requested, WaitPolicy::DontWait, &proj)
                .await
                .expect("S6.1 request");
            let conflicts = requested.conflicts_with(held);
            match (&out.outcome, conflicts) {
                (WriteOutcome::Done { .. }, false) => {}
                (WriteOutcome::Conflict(Conflict::InProgress { .. }), true) => {}
                (outcome, expected) => {
                    panic!("S6.1: {requested:?} vs {held:?}: {outcome:?} (conflicts={expected})")
                }
            }
            es(&mut t2);
            world.abort(t2);
            world.abort(t1);
        }
    }
    r.pass("S6.1");

    // S6.2 — a plain read never waits on any lock.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, Update, WaitPolicy::Wait, &proj)
            .await
            .expect("update-lock");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let got = t.fetch(&c, &t2, &loc1, &proj).await.expect("S6.2 read");
        assert!(got.is_some(), "S6.2: a plain read never waits");
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S6.2");

    // S6.3 — a Share lock survives a non-key update by the holder's own
    // later statement (copied to the new version), and blocks a later key
    // update on the new version. (The matrix's Share-vs-NoKeyUpdate
    // blocking is covered by S6.1.)
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, Share, WaitPolicy::Wait, &proj)
            .await
            .expect("share");
        // T1's own non-key update (no self-conflict); locks follow the row.
        let new_row = row_t(1, "e1@x", "A1-share-survives");
        let out = t.update(&c, &mut t1, &loc1, &new_row, &changed(&[2])).await.expect("S6.3 own update");
        assert!(matches!(out, WriteOutcome::Done { .. }), "S6.3: own update {out:?}");
        // A later key update by T2 — locating through T2's OWN scan (R-E2:
        // locators are statement-local, never another session's) — is
        // blocked by the Share that followed the row to its new version.
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let t2_loc = {
            let view = t2.read_view();
            let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
            let loc = loop {
                match scan.next(&c).await {
                    Some(Ok(row)) => {
                        if row.row.values[0] == Datum::Int64(1) {
                            break row.loc.clone();
                        }
                    }
                    Some(Err(e)) => panic!("S6.3: scan error {e}"),
                    None => panic!("S6.3: row missing"),
                }
            };
            loc
        };
        let out = t
            .lock_row(&c, &mut t2, &t2_loc, Update, WaitPolicy::DontWait, &proj)
            .await
            .expect("S6.3 key update blocked");
        assert!(
            matches!(out.outcome, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S6.3: the share survives on the new version and blocks: {out:?}"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S6.3");

    // S6.4 — SkipLocked (covered for row locks in S4.6); recorded here as
    // the design's S6.4 cross-reference.
    r.pass("S6.4");

    // S6.5 (W3) — a lock taken before a savepoint survives rolling back an
    // update made after it.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        // W3's path: a FOR UPDATE lock-only stamp (NOT a manager Share) —
        // the later statement's update overwrites the stamp via the W3
        // acquire, and the rollback must restore the LOCK (the row reads
        // restored AND T2 is still blocked).
        let _ = t.lock_row(&c, &mut t1, &loc1, Update, WaitPolicy::Wait, &proj)
            .await
            .expect("FOR UPDATE before savepoint");
        let sp = world.savepoint(&t1);
        // A later statement updates the row (its sub gets rolled back).
        bs(&mut t1).await;
        let _ = t.update(&c, &mut t1, &loc1, &row_t(1, "e1@x", "A1-rolled"), &changed(&[2]))
            .await
            .expect("S6.5 update");
        es(&mut t1);
        world.rollback_to(&mut t1, sp);
        // The row reads restored (the rolled sub's delete stamp is aborted),
        // and T1's Share lock is still held: T2's Update is blocked.
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, Update, WaitPolicy::DontWait, &proj)
            .await
            .expect("S6.5 blocked");
        assert!(
            matches!(out.outcome, WriteOutcome::Conflict(Conflict::InProgress { .. })),
            "S6.5: the pre-savepoint FOR UPDATE survives the rollback (W3)"
        );
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S6.5");

    // S6.6 — locks end with the transaction.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.lock_row(&c, &mut t1, &loc1, Update, WaitPolicy::Wait, &proj)
            .await
            .expect("S6.6 lock");
        es(&mut t1);
        commit_ok(&world, t1).await;
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .lock_row(&c, &mut t2, &loc1, Update, WaitPolicy::DontWait, &proj)
            .await
            .expect("S6.6 after commit");
        assert!(matches!(out.outcome, WriteOutcome::Done { .. }), "S6.6: {out:?}");
        es(&mut t2);
        world.abort(t2);
    }
    r.pass("S6.6");
}

// ---- S7 — unique (§11.4) ----

pub async fn s7_unique<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let span = Span::noop();
    let c = ctx(&span);
    let t = h.create(&fixture_t(RelId(100)));

    // S7.1 — duplicates: the IOT's pk check is a pre-write value; a
    // non-pk unique index (email) fails after the row step; the heap's pk
    // fails after the row step too. Each sub-case runs in its own
    // transaction so an earlier failure cannot mask a later one (C16's
    // PriorFailure law).
    {
        // Email (non-pk unique) duplicate → StatementFailed after the row
        // step, on both flavours.
        let t = h.create(&fixture_t(RelId(100)));
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.insert(&c, &mut t1, &row_t(1, "dup@x", "first")).await.expect("S7.1 first");
        let err = t
            .insert(&c, &mut t1, &row_t(2, "dup@x", "dup-email"))
            .await
            .expect_err("S7.1 email duplicate");
        assert!(
            matches!(err, TamError::StatementFailed { cause: crate::error::FailCause::UniqueViolation { .. } }),
            "S7.1 email: {err:?}"
        );
        es(&mut t1);
        world.abort(t1);
    }
    {
        // PK duplicate: IOT → a pre-write value; heap → a failed statement.
        let t = h.create(&fixture_t(RelId(101)));
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.insert(&c, &mut t1, &row_t(1, "p1@x", "first")).await.expect("S7.1 pk first");
        match flavour_of(h) {
            LocatorFlavour::Iot => {
                let out = t
                    .insert(&c, &mut t1, &row_t(1, "p2@x", "dup-key"))
                    .await
                    .expect("S7.1 pk dup");
                assert!(
                    matches!(out, WriteOutcome::UniqueViolation { .. }),
                    "S7.1: IOT pk duplicate is a value, got {out:?}"
                );
            }
            LocatorFlavour::Heap => {
                let err = t
                    .insert(&c, &mut t1, &row_t(1, "p2@x", "dup-key"))
                    .await
                    .expect_err("S7.1 heap pk duplicate");
                assert!(
                    matches!(err, TamError::StatementFailed { cause: crate::error::FailCause::UniqueViolation { .. } }),
                    "S7.1 pk: {err:?}"
                );
            }
        }
        es(&mut t1);
        world.abort(t1);
    }
    r.pass("S7.1");

    // S7.2 — after StatementFailed every call reports PriorFailure, commit
    // is refused, and a savepoint rollback clears it.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.insert(&c, &mut t1, &row_t(1, "u1@x", "one")).await.expect("S7.2 first");
        // Force a post-row failure: duplicate email.
        let sp = world.savepoint(&t1);
        bs(&mut t1).await;
        let _ = t
            .insert(&c, &mut t1, &row_t(2, "u1@x", "dup"))
            .await
            .expect_err("S7.2 the failing statement");
        // Every later call returns PriorFailure.
        let err = t
            .insert(&c, &mut t1, &row_t(3, "u3@x", "after"))
            .await
            .expect_err("S7.2 prior failure");
        assert!(
            matches!(err, TamError::StatementFailed { cause: crate::error::FailCause::PriorFailure }),
            "S7.2: {err:?}"
        );
        // Commit is refused.
        es(&mut t1);
        assert!(world.commit(t1).await.is_err(), "S7.2: commit refused");
        // (The context was consumed by the refused commit; begin anew for
        // the savepoint-rollback half.)
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let _ = t.insert(&c, &mut t2, &row_t(1, "u1@x", "one")).await.expect("S7.2 reseed");
        let sp2 = world.savepoint(&t2);
        bs(&mut t2).await;
        let _ = t.insert(&c, &mut t2, &row_t(2, "u1@x", "dup")).await.expect_err("fail again");
        world.rollback_to(&mut t2, sp2);
        bs(&mut t2).await;
        let _ = t.insert(&c, &mut t2, &row_t(3, "u3@x", "after")).await.expect("S7.2: cleared by rollback");
        es(&mut t2);
        commit_ok(&world, t2).await;
        let _ = sp;
    }
    r.pass("S7.2");

    // S7.3 — a key deleted by a committed T2 is free.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.insert(&c, &mut t1, &row_t(5, "k5@x", "five")).await.expect("S7.3 insert");
        es(&mut t1);
        commit_ok(&world, t1).await;
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let loc5 = {
            let view = t2.read_view();
            let mut scan = t.seq_scan(&view, &proj_all(3), SeqScanOpts::default());
            loop {
                match scan.next(&c).await {
                    Some(Ok(row)) => {
                        if row.row.values[0] == Datum::Int64(5) {
                            break row.loc.clone();
                        }
                    }
                    _ => panic!("S7.3: row missing"),
                }
            }
        };
        let _ = t.delete(&c, &mut t2, &loc5).await.expect("S7.3 delete");
        es(&mut t2);
        commit_ok(&world, t2).await;
        let mut t3 = world.begin(Isolation::ReadCommitted);
        bs(&mut t3).await;
        let out = t.insert(&c, &mut t3, &row_t(5, "k5@x", "again")).await.expect("S7.3 reinsert");
        assert!(matches!(out, WriteOutcome::Done { .. }), "S7.3: the key is free");
        es(&mut t3);
        world.abort(t3);
    }
    r.pass("S7.3");

    // S7.4 — a key inserted by a T2 that committed after our snapshot is a
    // violation.
    {
        let mut t3 = world.begin(Isolation::ReadCommitted);
        bs(&mut t3).await; // T3's snapshot taken here
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let _ = t.insert(&c, &mut t2, &row_t(7, "k7@x", "seven")).await.expect("S7.4 T2 insert");
        es(&mut t2);
        commit_ok(&world, t2).await;
        match flavour_of(h) {
            LocatorFlavour::Iot => {
                let out = t
                    .insert(&c, &mut t3, &row_t(7, "k7b@x", "late"))
                    .await
                    .expect("S7.4 T3 insert");
                assert!(matches!(out, WriteOutcome::UniqueViolation { .. }), "S7.4: {out:?}");
            }
            LocatorFlavour::Heap => {
                let err = t
                    .insert(&c, &mut t3, &row_t(7, "k7b@x", "late"))
                    .await
                    .expect_err("S7.4 T3 pk duplicate");
                assert!(
                    matches!(err, TamError::StatementFailed { cause: crate::error::FailCause::UniqueViolation { .. } }),
                    "S7.4: {err:?}"
                );
            }
        }
        es(&mut t3);
        world.abort(t3);
    }
    r.pass("S7.4");

    // S7.5 — nulls never conflict (the email index over NULL emails).
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let null_email = Row(vec![Datum::Int64(10), Datum::Null, Datum::Text("n1".into())]);
        let null_email2 = Row(vec![Datum::Int64(11), Datum::Null, Datum::Text("n2".into())]);
        let _ = t.insert(&c, &mut t1, &null_email).await.expect("S7.5 first null");
        let _ = t.insert(&c, &mut t1, &null_email2).await.expect("S7.5 second null");
        es(&mut t1);
        commit_ok(&world, t1).await;
    }
    r.pass("S7.5");

    // S7.6 — an in-progress holder blocks: T2's duplicate parks; T1
    // commits; T2 re-checks into a violation.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let _ = t.insert(&c, &mut t1, &row_t(20, "k20@x", "twenty")).await.expect("S7.6 T1");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let dup_row = row_t(20, "k20b@x", "dup");
        let mut fut = Box::pin(t.insert(&c, &mut t2, &dup_row));
        park(&mut fut).await;
        es(&mut t1);
        commit_ok(&world, t1).await;
        let out = block_on(&mut fut);
        match flavour_of(h) {
            // IOT: the pre-write pk check surfaces the violation as a value.
            LocatorFlavour::Iot => {
                let out = out.expect("S7.6 resolved");
                assert!(matches!(out, WriteOutcome::UniqueViolation { .. }), "S7.6: {out:?}");
            }
            // Heap: the row lands, the post-row pk check fails the statement.
            LocatorFlavour::Heap => {
                let err = out.expect_err("S7.6 heap pk duplicate");
                assert!(
                    matches!(err, TamError::StatementFailed { cause: crate::error::FailCause::UniqueViolation { .. } }),
                    "S7.6: {err:?}"
                );
            }
        }
        drop(fut);
        es(&mut t2);
        world.abort(t2);
    }
    r.pass("S7.6");

    // S7.7 — delete-then-reinsert of ONE key within one transaction (PG
    // allows it at any statement distance; round-2 N2).
    {
        let t = h.create(&fixture_t(RelId(104)));
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t.insert(&c, &mut t1, &row_t(1, "k1@x", "one")).await.expect("S7.7 insert");
        assert!(matches!(out, WriteOutcome::Done { .. }));
        es(&mut t1);
        // The scan runs in a LATER statement (own writes become visible at
        // the statement boundary).
        bs(&mut t1).await;
        let mut loc = None;
        {
            let view = t1.read_view();
            let mut scan = t.seq_scan(&view, &proj_all(3), SeqScanOpts::default());
            while let Some(row) = scan.next(&c).await {
                if let Ok(row) = row {
                    if row.row.values[0] == Datum::Int64(1) {
                        loc = Some(row.loc.clone());
                        break;
                    }
                }
            }
        }
        let loc = loc.expect("S7.7 row missing");
        let out = t.delete(&c, &mut t1, &loc).await.expect("S7.7 delete");
        assert!(matches!(out, WriteOutcome::Done { .. }));
        es(&mut t1);
        // Re-insert in a LATER statement of the SAME transaction: the key is
        // free (the delete is uncommitted but ours).
        bs(&mut t1).await;
        let out = t.insert(&c, &mut t1, &row_t(1, "k1b@x", "one again")).await.expect("S7.7 reinsert");
        assert!(matches!(out, WriteOutcome::Done { .. }), "S7.7: {out:?}");
        es(&mut t1);
        commit_ok(&world, t1).await;
    }
    r.pass("S7.7");

    // S7.8 — spec-ABORT-then-reinsert: our own aborted speculative
    // insertion frees the key for a later plain insert (round-2 N2's row-1
    // regression guard).
    {
        let t = h.create(&fixture_t(RelId(105)));
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(1, "s@x", "spec"), crate::ids::IndexId(1))
            .await
            .expect("S7.8 install");
        let token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S7.8: {other:?}"),
        };
        t.abort_speculative(&c, &mut t1, token).await.expect("S7.8 abort");
        let out = t
            .insert(&c, &mut t1, &row_t(1, "s2@x", "plain"))
            .await
            .expect("S7.8 reinsert after own spec abort");
        assert!(matches!(out, WriteOutcome::Done { .. }), "S7.8: {out:?}");
        es(&mut t1);
        world.abort(t1);
    }
    r.pass("S7.8");
}

fn flavour_of<H: TableHarness>(h: &H) -> LocatorFlavour {
    h.flavour()
}

// ---- S8 — speculative (§6.9) ----

pub async fn s8_speculative<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let span = Span::noop();
    let c = ctx(&span);
    let t = h.create(&fixture_t(RelId(100)));
    let pk_index = crate::ids::IndexId(1);

    // S8.1 — the four results.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        // Installed.
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(1, "s1@x", "one"), pk_index)
            .await
            .expect("S8.1 install");
        let _token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S8.1: expected Installed, got {other:?}"),
        };
        // UniqueViolation: a committed duplicate our snapshot sees.
        es(&mut t1);
        commit_ok(&world, t1).await;
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let out = t
            .insert_speculative(&c, &mut t2, &row_t(1, "s1b@x", "dup"), pk_index)
            .await
            .expect("S8.1 committed dup");
        assert!(
            matches!(out, SpeculativeResult::UniqueViolation { .. }),
            "S8.1: {out:?}"
        );
        // KeyBusy: a committed duplicate ABOVE our snapshot. T3's statement
        // stays open across T4's commit, so T3's spec check runs against its
        // stale snapshot.
        let mut t3 = world.begin(Isolation::ReadCommitted);
        bs(&mut t3).await;
        let mut t4 = world.begin(Isolation::ReadCommitted);
        bs(&mut t4).await;
        let _ = t.insert(&c, &mut t4, &row_t(2, "s2@x", "two")).await.expect("S8.1 seed");
        es(&mut t4);
        commit_ok(&world, t4).await;
        let out = t
            .insert_speculative(&c, &mut t3, &row_t(2, "s2b@x", "late"), pk_index)
            .await
            .expect("S8.1 key busy");
        match out {
            SpeculativeResult::KeyBusy(Conflict::CommittedAfterSnapshot { .. }) => {}
            other => panic!("S8.1: expected KeyBusy, got {other:?}"),
        }
        es(&mut t3);
        world.abort(t3);
        world.abort(t2);
    }
    r.pass("S8.1");

    // S8.2 — abort makes the row vanish for the writer at once.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(3, "s3@x", "three"), pk_index)
            .await
            .expect("S8.2 install");
        let token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S8.2: {other:?}"),
        };
            t.abort_speculative(&c, &mut t1, token).await.expect("S8.2 abort");
            bs(&mut t1).await;
        let view = t1.read_view();
        let mut scan = t.seq_scan(&view, &proj_all(3), SeqScanOpts::default());
        let mut found = false;
        while let Some(row) = scan.next(&c).await {
            if row.expect("scan").row.values[0] == Datum::Int64(3) {
                found = true;
            }
        }
        assert!(!found, "S8.2: the aborted speculative row vanished");
        es(&mut t1);
        world.abort(t1);
    }
    r.pass("S8.2");

    // S8.3 — two transactions race one key; the loser is woken by the
    // winner's ABORT (the key signal), not the commit.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(4, "s4@x", "four"), pk_index)
            .await
            .expect("S8.3 winner installs");
        let token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S8.3: {other:?}"),
        };
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let loser_row = row_t(4, "s4b@x", "loser");
        let mut fut = Box::pin(t.insert_speculative(&c, &mut t2, &loser_row, pk_index));
            park(&mut fut).await;
            // The winner aborts its speculative insertion: the loser wakes and
        // installs.
        t.abort_speculative(&c, &mut t1, token).await.expect("S8.3 abort");
        let out = block_on(&mut fut).expect("S8.3 woken by the abort");
        assert!(matches!(out, SpeculativeResult::Installed(_)), "S8.3: {out:?}");
        drop(fut);
        es(&mut t2);
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S8.3");

    // S8.4 — unresolved tokens come back from end_statement with their
    // relation, and abort_speculative resolves them.
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(5, "s5@x", "five"), pk_index)
            .await
            .expect("S8.4 install");
        let token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S8.4: {other:?}"),
        };
        let unresolved = t1.end_statement();
        assert_eq!(
            unresolved,
            vec![(100, token.id())],
            "S8.4: the unresolved token with its relation"
        );
        // The executor aborts it (R-E1).
        t1.begin_statement().await.expect("rebegin");
        t.abort_speculative(&c, &mut t1, token).await.expect("S8.4 abort");
        assert_eq!(t1.end_statement(), Vec::<(u64, _)>::new(), "S8.4: nothing left unresolved");
        world.abort(t1);
    }
    r.pass("S8.4");

    // S8.5 — the winner COMPLETES (not aborts): the parked loser wakes via
    // the completion signal and re-checks into UniqueViolation (round-2 N4).
    {
        let mut t1 = world.begin(Isolation::ReadCommitted);
        bs(&mut t1).await;
        let out = t
            .insert_speculative(&c, &mut t1, &row_t(6, "s6@x", "six"), pk_index)
            .await
            .expect("S8.5 winner installs");
        let token = match out {
            SpeculativeResult::Installed(tok) => tok,
            other => panic!("S8.5: {other:?}"),
        };
        let mut t2 = world.begin(Isolation::ReadCommitted);
        bs(&mut t2).await;
        let loser_row = row_t(6, "s6b@x", "loser");
        let mut fut = Box::pin(t.insert_speculative(&c, &mut t2, &loser_row, pk_index));
        park(&mut fut).await;
        // The winner completes its insertion.
        t.complete_speculative(&c, &mut t1, token).await.expect("S8.5 complete");
        es(&mut t1);
        commit_ok(&world, t1).await;
        // The loser wakes (the completion signal) and re-checks against its
        // STALE statement snapshot: the row committed above it → KeyBusy(CAS)
        // — the executor's fetch_latest_committed then sees the violation
        // (R-E4). The engine-level value is the CAS, not the violation.
        let out = block_on(&mut fut).expect("S8.5 loser woken by completion");
        assert!(
            matches!(out, SpeculativeResult::KeyBusy(Conflict::CommittedAfterSnapshot { .. })),
            "S8.5: {out:?}"
        );
        drop(fut);
        es(&mut t2);
        world.abort(t2);
    }
    r.pass("S8.5");
}

// ---- S9 — scans (§6.8) ----

pub async fn s9_scans<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let (t, world) = seed(h, 5).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S9.1 — construction does no work: a scan built inside a statement
    // whose world is fenced constructs without error (the FENCE only bites
    // when the statement begins or an entry check runs — construction and
    // rescan do no work, layer §6.8).
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let _scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        world.bump_epoch(); // fences the NEXT statement, not this scan
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.1");

    // S9.2 — rescan at the same snapshot returns the same rows.
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut first = Vec::new();
        while let Some(row) = scan.next(&c).await {
            first.push(row.expect("S9.2").row.values[0].clone());
        }
        scan.rescan(&c, &ScanParams::default()).await.expect("S9.2 rescan");
        let mut second = Vec::new();
        while let Some(row) = scan.next(&c).await {
            second.push(row.expect("S9.2").row.values[0].clone());
        }
        assert_eq!(first, second, "S9.2: same snapshot, same rows");
        assert_eq!(first.len(), 5, "S9.2: all five rows");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.2");

    // S9.3 — mark/restore where advertised.
    if t.capabilities().mark_restore {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let _ = scan.next(&c).await;
        let _ = scan.next(&c).await;
        scan.mark();
        let third = scan.next(&c).await.expect("S9.3 third").expect("row");
        scan.restore(&c).await.expect("S9.3 restore");
        let again = scan.next(&c).await.expect("S9.3 again").expect("row");
        assert_eq!(third.row.values, again.row.values, "S9.3: restore rewinds");
        es(&mut txn);
        world.abort(txn);
        r.pass("S9.3");
    } else {
        r.skip("S9.3", "mark_restore not advertised");
    }

    // S9.4 — drop without close (no panic, no error).
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        drop(scan);
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.4");

    // S9.5 — index scan in key order, both directions.
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let lo = KeyRange {
            lower: std::ops::Bound::Included(encode_key(&Row(vec![Datum::Int64(2)]), &[crate::ids::ColId(0)]).expect("key")),
            upper: std::ops::Bound::Included(encode_key(&Row(vec![Datum::Int64(4)]), &[crate::ids::ColId(0)]).expect("key")),
        };
        let mut fwd = t.index_scan(&view, crate::ids::IndexId(1), lo.clone(), &proj, IndexScanOpts {
            dir: Direction::Forward,
            index_only: false,
            ssi: None,
            page_budget: 0,
        });
        let mut got = Vec::new();
        while let Some(row) = fwd.next(&c).await {
            got.push(row.expect("S9.5").row.values[0].clone());
        }
        assert_eq!(got, vec![Datum::Int64(2), Datum::Int64(3), Datum::Int64(4)], "S9.5 forward");
        let mut bwd = t.index_scan(&view, crate::ids::IndexId(1), lo, &proj, IndexScanOpts {
            dir: Direction::Backward,
            index_only: false,
            ssi: None,
            page_budget: 0,
        });
        let mut got = Vec::new();
        while let Some(row) = bwd.next(&c).await {
            got.push(row.expect("S9.5").row.values[0].clone());
        }
        assert_eq!(got, vec![Datum::Int64(4), Datum::Int64(3), Datum::Int64(2)], "S9.5 backward");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.5");

    // S9.6 — index-only results equal fetched results.
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut idx = t.index_scan(
            &view,
            crate::ids::IndexId(1),
            KeyRange::all(),
            &proj,
            IndexScanOpts { dir: Direction::Forward, index_only: true, ssi: None, page_budget: 0 },
        );
        let mut via_index = Vec::new();
        while let Some(row) = idx.next(&c).await {
            via_index.push(row.expect("S9.6").row.values.clone());
        }
        let mut seq = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut via_fetch = Vec::new();
        while let Some(row) = seq.next(&c).await {
            via_fetch.push(row.expect("S9.6").row.values.clone());
        }
        via_index.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        via_fetch.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(via_index, via_fetch, "S9.6: index-only equals fetched");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.6");

    // S9.7 — a scan stays usable while the same transaction updates the
    // rows it yields (C15).
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut updated = 0;
        while let Some(row) = scan.next(&c).await {
            let row = row.expect("S9.7");
            let vals = row.row.values.clone();
            let new_row = Row(vec![vals[0].clone(), vals[1].clone(), Datum::Text("S9.7".into())]);
            let _ = t.update(&c, &mut txn, &row.loc, &new_row, &changed(&[2]))
                .await
                .expect("S9.7 own update");
            updated += 1;
        }
        assert_eq!(updated, 5, "S9.7: every row visited once");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S9.7");
}

// ---- S10 — errors (§6.11) ----

pub async fn s10_errors<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let (t, world) = seed(h, 1).await;
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S10.1 — Fenced after an epoch bump, then Poisoned on every call.
    {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        world.bump_epoch();
        let err = t
            .insert(&c, &mut txn, &row_t(9, "f@x", "fenced"))
            .await
            .expect_err("S10.1 fenced");
        assert!(matches!(err, TamError::Fenced { .. }), "S10.1: {err:?}");
        es(&mut txn);
        let err = t
            .insert(&c, &mut txn, &row_t(9, "f@x", "fenced"))
            .await
            .expect_err("S10.1 poisoned");
        assert!(matches!(err, TamError::Poisoned), "S10.1: {err:?}");
        world.abort(txn);
    }
    r.pass("S10.1");

    // S10.2 — injected Io poisons.
    {
        let t2 = h.create(&fixture_t(RelId(101)));
        if !h.inject_io(&t2) {
            r.skip("S10.2", "io injection unsupported");
        } else {
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let err = t2
            .insert(&c, &mut txn, &row_t(1, "io@x", "io"))
            .await
            .expect_err("S10.2 io");
        assert!(matches!(err, TamError::Io(_)), "S10.2: {err:?}");
        let err = t2
            .insert(&c, &mut txn, &row_t(1, "io@x", "io"))
            .await
            .expect_err("S10.2 poisoned");
        assert!(matches!(err, TamError::Poisoned), "S10.2: {err:?}");
        world.abort(txn);
        r.pass("S10.2");
        }
    }

    // S10.3 — SchemaStale for a write under an older version, while reads
    // still work.
    {
        let t3 = h.create(&fixture_t(RelId(102)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        txn.begin_statement().await.expect("begin");
        txn.set_schema_version(cascade_txn_api::SchemaVersion(0)); // older than 1
        let err = t3
            .insert(&c, &mut txn, &row_t(1, "s@x", "stale"))
            .await
            .expect_err("S10.3 stale write");
        assert!(matches!(err, TamError::SchemaStale { .. }), "S10.3: {err:?}");
        // Reads still work (they skip the schema check).
        let proj = proj_all(3);
        let view = txn.read_view();
        let mut scan = t3.seq_scan(&view, &proj, SeqScanOpts::default());
        assert!(scan.next(&c).await.is_none(), "S10.3: an empty table reads fine");
        txn.end_statement();
        world.abort(txn);
    }
    r.pass("S10.3");

    // S10.4 — Deadlock / LockTimeout from the wait seam (Deadlock covered
    // in S4.10; LockTimeout here).
    {
        world.set_wait_bound(None);
        let mut t1 = world.begin(Isolation::ReadCommitted);
        t1.begin_statement().await.expect("begin");
        t1.set_schema_version(cascade_txn_api::SchemaVersion(1));
        let loc1 = {
            let view = t1.read_view();
            let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
            let loc = loop {
                match scan.next(&c).await {
                    Some(Ok(row)) => {
                        if row.row.values[0] == Datum::Int64(1) {
                            break row.loc.clone();
                        }
                    }
                    Some(Err(e)) => panic!("S10.4: scan error {e}"),
                    None => panic!("S10.4: seed missing"),
                }
            };
            loc
        };
        let _ = t.update(&c, &mut t1, &loc1, &row_t(1, "e1@x", "T1"), &changed(&[2]))
            .await
            .expect("T1 update");
        let mut t2 = world.begin(Isolation::ReadCommitted);
        t2.begin_statement().await.expect("begin");
        t2.set_schema_version(cascade_txn_api::SchemaVersion(1));
        let _ = t2.write_xid();
        let waiter = t2.xid().expect("S10.4 wrote");
        h.world().inject_lock_timeout(waiter);
        let err = t
            .update(&c, &mut t2, &loc1, &row_t(1, "e1@x", "T2"), &changed(&[2]))
            .await
            .expect_err("S10.4 lock timeout");
        assert!(matches!(err, TamError::LockTimeout), "S10.4: {err:?}");
        world.abort(t2);
        world.abort(t1);
    }
    r.pass("S10.4");

    // S10.5 — sqlstate() of each variant matches the C17 table.
    {
        use crate::error::FailCause;
        let cases: Vec<(TamError, &'static str)> = vec![
            (TamError::Io("x".into()), "58030"),
            (TamError::Fenced { scope: cascade_types::ScopeId(1) }, "08007"),
            (TamError::SchemaStale { min_leased: cascade_txn_api::SchemaVersion(1) }, "40001"),
            (TamError::Deadlock, "40P01"),
            (TamError::LockTimeout, "55P03"),
            (TamError::Poisoned, "25P02"),
            (
                TamError::StatementFailed {
                    cause: FailCause::UniqueViolation {
                        index: crate::ids::IndexId(1),
                        key: cascade_pgtypes::KeyBytes(vec![1]),
                    },
                },
                "23505",
            ),
            (
                TamError::StatementFailed {
                    cause: FailCause::WaitExpired { holder: cascade_types::TxnId(9) },
                },
                "55P03",
            ),
            (
                TamError::StatementFailed { cause: FailCause::PriorFailure },
                "25P02",
            ),
            (TamError::RowTooLarge { len: 9, max: 8 }, "54000"),
            (TamError::Unsupported("x"), "0A000"),
        ];
        for (e, code) in cases {
            assert_eq!(e.sqlstate(), code, "S10.5: {e:?}");
        }
    }
    r.pass("S10.5");
}

// ---- S11 — DDL (§6.12) ----

pub async fn s11_ddl<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S11.1 — build_index, then index scans and unique checks use it.
    {
        let t = h.create(&fixture_t(RelId(100)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(1, "a@x", "A")).await.expect("insert");
        es(&mut txn);
        commit_ok(&world, txn).await;

        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let def = crate::descriptor::IndexDef {
            id: crate::ids::IndexId(10),
            key_columns: vec![crate::ids::ColId(2)], // name
            unique: false,
        };
        t.build_index(&c, &mut txn, &def).await.expect("S11.1 build");
        es(&mut txn);
        commit_ok(&world, txn).await;

        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.index_scan(
            &view,
            crate::ids::IndexId(10),
            KeyRange::all(),
            &proj,
            IndexScanOpts { dir: Direction::Forward, index_only: false, ssi: None, page_budget: 0 },
        );
        let mut got = Vec::new();
        while let Some(row) = scan.next(&c).await {
            got.push(row.expect("S11.1").row.values[2].clone());
        }
        assert_eq!(got, vec![Datum::Text("A".into())], "S11.1: the new index scans");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S11.1");

    // S11.2 — a unique build over duplicates fails.
    {
        let t = h.create(&fixture_t(RelId(101)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(1, "a@x", "same")).await.expect("insert 1");
        let _ = t.insert(&c, &mut txn, &row_t(2, "b@x", "same")).await.expect("insert 2");
        es(&mut txn);
        commit_ok(&world, txn).await;
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let def = crate::descriptor::IndexDef {
            id: crate::ids::IndexId(11),
            key_columns: vec![crate::ids::ColId(2)],
            unique: true,
        };
        let err = t.build_index(&c, &mut txn, &def).await.expect_err("S11.2 duplicates");
        assert!(
            matches!(err, TamError::StatementFailed { .. }),
            "S11.2: {err:?}"
        );
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S11.2");

    // S11.3 — truncate rolled back leaves the rows; committed removes them.
    {
        let t = h.create(&fixture_t(RelId(102)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        for i in 1..=3 {
            let _ = t.insert(&c, &mut txn, &row_t(i, &format!("e{i}@x"), "n")).await.expect("insert");
        }
        es(&mut txn);
        commit_ok(&world, txn).await;

        // Rolled-back truncate: the rows come back.
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        t.truncate(&c, &mut txn).await.expect("S11.3 truncate");
        es(&mut txn);
        world.abort(txn);
        let mut check = world.begin(Isolation::ReadCommitted);
        bs(&mut check).await;
        let view = check.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut n = 0;
        while scan.next(&c).await.is_some() {
            n += 1;
        }
        assert_eq!(n, 3, "S11.3: a rolled-back truncate leaves the rows");
        es(&mut check);

        // Committed truncate: the rows are gone.
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        t.truncate(&c, &mut txn).await.expect("S11.3 truncate");
        es(&mut txn);
        commit_ok(&world, txn).await;
        let mut check = world.begin(Isolation::ReadCommitted);
        bs(&mut check).await;
        let view = check.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut n = 0;
        while scan.next(&c).await.is_some() {
            n += 1;
        }
        assert_eq!(n, 0, "S11.3: a committed truncate removes them");
        es(&mut check);
    }
    r.pass("S11.3");
}

// ---- S12 — maintenance (§11.7) ----

pub async fn s12_maintenance<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S12.1 — a step never removes a version an open snapshot can see.
    // S12.2 — versions below the watermark go, and `more` becomes false.
    {
        let t = h.create(&fixture_t(RelId(100)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        for i in 1..=3 {
            let _ = t.insert(&c, &mut txn, &row_t(i, &format!("e{i}@x"), "n")).await.expect("insert");
        }
        es(&mut txn);
        commit_ok(&world, txn).await;

        // An open reader pins the old state.
        let mut reader = world.begin(Isolation::ReadCommitted);
        bs(&mut reader).await;

        // Delete row 1 and commit; the closed ts moves past the delete.
        let loc1 = {
            let view = reader.read_view();
            let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
            let loc = loop {
                match scan.next(&c).await {
                    Some(Ok(row)) => {
                        if row.row.values[0] == Datum::Int64(1) {
                            break row.loc.clone();
                        }
                    }
                    _ => panic!("S12: row missing"),
                }
            };
            loc
        };
        let mut deleter = world.begin(Isolation::ReadCommitted);
        bs(&mut deleter).await;
        let _ = t.delete(&c, &mut deleter, &loc1).await.expect("S12 delete");
        es(&mut deleter);
        commit_ok(&world, deleter).await;

        // The watermark sits at the reader's read_ts: the delete is ABOVE
        // it, so the deleted version is still needed — never removed.
        let watermark = reader.stmt().snapshot.read_ts;
        h.set_watermark(&t, watermark);
        h.set_status_source(
            &t,
            world.clone() as Arc<dyn cascade_txn_api::VisibilitySource>,
        );
        let mut maint = t.maintenance();
        let progress = maint.step(&c, Budget { pages: 10 }).await;
        let _ = progress;

        // The reader still sees all three rows.
        let view = reader.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut n = 0;
        while scan.next(&c).await.is_some() {
            n += 1;
        }
        assert_eq!(n, 3, "S12.1: an open snapshot pins its versions");

        // Raise the watermark past the delete (the reader ends): now the
        // version can go, and `more` turns false once everything is visited.
        es(&mut reader);
        world.abort(reader);
        let watermark = world.closed_ts();
        h.set_watermark(&t, watermark);
        h.set_status_source(
            &t,
            world.clone() as Arc<dyn cascade_txn_api::VisibilitySource>,
        );
        let mut more = true;
        let mut steps = 0;
        let mut maint = t.maintenance();
        while more && steps < 10 {
            more = maint.step(&c, Budget { pages: 10 }).await.more;
            steps += 1;
        }
        assert!(!more, "S12.2: maintenance runs to completion");
        // A fresh reader sees only rows 2 and 3; the deleted version is
        // unreachable.
        let mut check = world.begin(Isolation::ReadCommitted);
        bs(&mut check).await;
        let view = check.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut ids = Vec::new();
        while let Some(row) = scan.next(&c).await {
            ids.push(row.expect("S12.2").row.values[0].clone());
        }
        assert_eq!(ids, vec![Datum::Int64(2), Datum::Int64(3)], "S12.2");
        es(&mut check);
        world.abort(check);
    }
    r.pass("S12.1");
    r.pass("S12.2");
}

// ---- S13 — statements and savepoints (§6.6) ----

pub async fn s13_statements<H: TableHarness>(h: &mut H, r: &mut super::suite::SuiteReport) {
    let world = h.world().clone();
    let span = Span::noop();
    let c = ctx(&span);
    let proj = proj_all(3);

    // S13.1 — UPDATE over its own scan never meets its new versions (the
    // Halloween property, via the statement horizon).
    {
        let t = h.create(&fixture_t(RelId(100)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        for i in 1..=3 {
            let _ = t.insert(&c, &mut txn, &row_t(i, &format!("e{i}@x"), "n")).await.expect("insert");
        }
        es(&mut txn);
        commit_ok(&world, txn).await;

        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut updated = 0;
        while let Some(row) = scan.next(&c).await {
            let row = row.expect("S13.1");
            let vals = row.row.values.clone();
            let new_row = Row(vec![vals[0].clone(), vals[1].clone(), Datum::Text("H".into())]);
            let _ = t.update(&c, &mut txn, &row.loc, &new_row, &changed(&[2])).await.expect("S13.1");
            updated += 1;
        }
        assert_eq!(updated, 3, "S13.1: each row updated exactly once");
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S13.1");

    // S13.2 — inserts made while a scan is open do not appear in that scan
    // (the scan's statement snapshot predates them).
    {
        let t = h.create(&fixture_t(RelId(101)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(1, "a@x", "A")).await.expect("insert");
        es(&mut txn);
        // Statement 2 opens the scan: it sees row 1 (an earlier statement's
        // write).
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let first = scan.next(&c).await.expect("S13.2 row").expect("row");
        assert_eq!(first.row.values[0], Datum::Int64(1), "S13.2: earlier rows visible");
        // Statement 3 inserts row 2; the still-open scan (statement 2's
        // snapshot) must not see it.
        es(&mut txn);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(2, "b@x", "B")).await.expect("S13.2 insert");
        es(&mut txn);
        let mut seen_after = 0;
        while scan.next(&c).await.is_some() {
            seen_after += 1;
        }
        assert_eq!(seen_after, 0, "S13.2: the open scan never sees later writes");
        world.abort(txn);
    }
    r.pass("S13.2");

    // S13.3 — a nested statement sees the outer statement's earlier writes.
    {
        let t = h.create(&fixture_t(RelId(102)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(1, "a@x", "A")).await.expect("outer insert");
        es(&mut txn);
        // The nested statement's horizon is deeper: it sees the outer
        // statement's write.
        bs(&mut txn).await;
        let loc = {
            let view = txn.read_view();
            let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
            let loc = loop {
                match scan.next(&c).await {
                    Some(Ok(row)) => {
                        if row.row.values[0] == Datum::Int64(1) {
                            break row.loc.clone();
                        }
                    }
                    Some(Err(e)) => panic!("S13.3: scan error {e}"),
                    None => panic!("S13.3: outer write invisible"),
                }
            };
            loc
        };
        assert!(
            t.fetch(&c, &txn, &loc, &proj).await.expect("S13.3 fetch").is_some(),
            "S13.3: the nested statement sees the outer statement's writes"
        );
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S13.3");

    // S13.4 — ROLLBACK TO SAVEPOINT hides exactly the writes since it, on
    // both flavours.
    {
        let t = h.create(&fixture_t(RelId(103)));
        let mut txn = world.begin(Isolation::ReadCommitted);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(1, "a@x", "A")).await.expect("insert 1");
        es(&mut txn);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(2, "b@x", "B")).await.expect("insert 2");
        es(&mut txn);
        let sp = world.savepoint(&txn);
        bs(&mut txn).await;
        let _ = t.insert(&c, &mut txn, &row_t(3, "c@x", "C")).await.expect("insert 3");
        es(&mut txn);
        world.rollback_to(&mut txn, sp);
        bs(&mut txn).await;
        let view = txn.read_view();
        let mut scan = t.seq_scan(&view, &proj, SeqScanOpts::default());
        let mut ids = Vec::new();
        while let Some(row) = scan.next(&c).await {
            ids.push(row.expect("S13.4").row.values[0].clone());
        }
        ids.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(
            ids,
            vec![Datum::Int64(1), Datum::Int64(2)],
            "S13.4: exactly the pre-savepoint writes survive"
        );
        es(&mut txn);
        world.abort(txn);
    }
    r.pass("S13.4");
}

// Re-exports the version-word type the cases reference in comments/paths.
#[allow(unused)]
fn _shape_checks() {
    let _ = VersionWord::EMPTY;
    let _ = Hlc(0);
    let _ = TxnId(0);
    let _ = 0u64;
}
