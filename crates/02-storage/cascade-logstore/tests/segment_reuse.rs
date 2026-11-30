//! §5.6 gates: retention-driven segment reuse. Segments whose every
//! extent is below the retained floor (with a durable manifest no longer
//! referencing them) are renamed to the next sequence number at roll
//! time and written again; recovery treats the stale frames of their
//! earlier life as end-of-stream (§5.7), never as corruption; reads
//! below the floor are `Truncated` before and after a crash.
//!
//! The geometry is deterministic: each mini-transaction lands in exactly
//! one 4 KiB frame (a ~130-byte group in a 4096-padded frame), so a
//! 32 KiB segment holds the control frame plus seven groups, then eight
//! groups per segment after that.

use std::sync::Arc;

use cascade_logstore::{Config, LogStore};
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{AppendMeta, KeyRef, RetentionHolder, StoreError};
use cascade_types::{Epoch, Hlc, Lsn, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};
use futures_lite::future::block_on;

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };
const SEG: u64 = 32 * 1024;

fn meta(ts: u64) -> AppendMeta {
    AppendMeta {
        max_commit_ts: Some(Hlc(ts)),
        writer_durable: Lsn(0),
    }
}

fn group_bytes(xid: u64, body: &[u8], at: u64) -> Vec<u8> {
    let ins = encode(
        &WalRecord::HeapInsert {
            xid,
            segment: SegmentId(1),
            cell: body.to_vec(),
        },
        Lsn(at),
        1,
    );
    let com = encode_with_flags(
        &WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        },
        Lsn(at + ins.len() as u64),
        1,
        FLAG_GROUP_END,
    );
    let mut b = ins;
    b.extend(com);
    b
}

struct Rig {
    dev: Arc<MemBlockDevice>,
    store: Arc<LogStore<MemBlockDevice>>,
}

fn open_on(dev: Arc<MemBlockDevice>) -> Arc<LogStore<MemBlockDevice>> {
    block_on(LogStore::open_with(
        dev.clone(),
        Config { cache_cap: 1 << 20, segment_size: SEG },
    ))
    .expect("opens")
}

fn fresh() -> Rig {
    let dev = Arc::new(MemBlockDevice::new());
    let store = open_on(dev.clone());
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    Rig { dev, store }
}

impl Rig {
    /// Appends groups `first..=last`, each one frame, waiting each one
    /// durable (one frame per group). Returns the LSN one past the last.
    fn append_range(&self, first: u64, last: u64) -> Lsn {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let mut at = 0u64;
        for i in 1..first {
            let g = group_bytes(i, &[0xA0 + (i as u8); 40], at);
            at += g.len() as u64;
        }
        for i in first..=last {
            let g = group_bytes(i, &[0xA0 + (i as u8); 40], at);
            block_on(self.store.append(&ctx, SCOPE, Epoch(1), Lsn(at), &g, meta(i)))
                .expect("appends");
            block_on(self.store.wait_durable(&ctx, SCOPE, Lsn(at + g.len() as u64)))
                .expect("flushes");
            at += g.len() as u64;
        }
        Lsn(at)
    }

    fn set_floor(&self, lsn: Lsn) {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        block_on(
            self.store
                .set_retained_from(&ctx, SCOPE, RetentionHolder::PageStore { instance: 1 }, lsn),
        )
        .expect("retention set");
    }

    fn read_at(&self, from: Lsn) -> Result<Vec<u8>, StoreError> {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let chunk =
            block_on(self.store.read_log(&ctx, SCOPE, from, 1 << 20))?;
        Ok(chunk.bytes)
    }
}

#[test]
fn a_retired_segment_is_reused_at_the_next_roll() {
    let rig = fresh();
    // Segments 0 and 1 fill (control frame + 7, then 8 groups); the roll
    // to segment 2 happens BEFORE any retirement — nothing is retired,
    // so the roll goes fresh.
    let end16 = rig.append_range(1, 16);
    assert!(
        rig.store.retired_segments().is_empty(),
        "no floor, no retirement"
    );
    // Retire everything below group 17: both segments' extents drop from
    // the index; the manifest write makes the retirement durable.
    rig.set_floor(end16);
    let retired = rig.store.retired_segments();
    assert!(retired.contains(&0) && retired.contains(&1), "retired {retired:?}");

    // Segments 2 (holding group 17) fills with 18..=24; the roll at 25
    // consumes the OLDEST retired segment (0) by renaming it.
    let end25 = rig.append_range(17, 25);
    assert!(
        !rig.store.retired_segments().contains(&0),
        "segment 0 was consumed by the roll"
    );
    assert!(
        rig.store.retired_segments().contains(&1),
        "segment 1 remains retired"
    );
    assert_eq!(rig.store.durable_lsn(SCOPE).expect("durable"), end25);

    // Everything at or above the floor reads back exactly.
    let got = rig.read_at(end16).expect("reads above the floor");
    assert_eq!(got.len() as u64, end25.0 - end16.0);
    // Below the floor: Truncated (§4.4 promise 3), never an error or a
    // silent serve of another segment's log.
    match rig.read_at(Lsn(0)) {
        Err(StoreError::Truncated { .. }) => {}
        other => panic!("expected Truncated below the floor, got {other:?}"),
    }

    // Reopen: recovery rebuilds from the manifest (whose index already
    // pruned the retired segments) — same state, same laws.
    let reopened = open_on(rig.dev.clone());
    assert_eq!(reopened.durable_lsn(SCOPE).expect("durable"), end25);
    let again = {
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let chunk = block_on(reopened.read_log(&ctx, SCOPE, end16, 1 << 20)).expect("reads");
        chunk.bytes
    };
    assert_eq!(again.len() as u64, end25.0 - end16.0);
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    match block_on(reopened.read_log(&ctx, SCOPE, Lsn(0), 1 << 20)) {
        Err(StoreError::Truncated { .. }) => {}
        other => panic!("expected Truncated below the floor after reopen, got {other:?}"),
    }
}

/// §5.7's new case reuse creates: the reused segment holds frames of its
/// EARLIER life beyond the new write head. Recovery must treat the first
/// stale frame as end-of-stream (the stream resumes there) — never as
/// corruption, and never serving the stale bytes.
#[test]
fn stale_frames_in_a_reused_segment_end_the_stream_quietly() {
    let rig = fresh();
    let end16 = rig.append_range(1, 16);
    rig.set_floor(end16);
    rig.append_range(17, 25); // consumes segment 0 into the roll
    assert!(!rig.store.retired_segments().contains(&0));

    // Exactly one frame lands in the reused segment beyond this point's
    // roll target: append to fill segment 2's remainder (groups 26..=31
    // wait — 24 already sits in segment 2; fill it), so the NEXT roll
    // consumes segment 1; then ONE group in segment 3 (the renamed
    // segment 1), and reopen: offset 4096 of that file holds segment 1's
    // stale frames.
    let end32 = rig.append_range(26, 31); // fills segment 2 (8 frames)
    rig.append_range(32, 32); // rolls into segment 3 (renamed segment 1)
    let durable = rig.store.durable_lsn(SCOPE).expect("durable");
    let _ = (end16, end32, durable);
    drop(rig.store);

    let reopened = open_on(rig.dev.clone());
    assert_eq!(
        reopened.durable_lsn(SCOPE).expect("durable"),
        durable,
        "recovery replays exactly the durable prefix"
    );
    // No scope is failed: the stale frame ended the stream, quietly.
    assert_eq!(
        reopened
            .appended_lsn(SCOPE)
            .expect("scope survives"),
        durable,
        "the stale frames of the earlier life are neither corruption nor data"
    );
}

/// Crash cuts across a stream that is rolling AND reusing every segment
/// (the retention floor tracks each ack, so completed segments retire
/// immediately and every roll past the first renames). Whatever was
/// acknowledged survives; the floor survives; reads below it are
/// Truncated — the §5.6 durability precondition is what a cut after a
/// retirement but before its manifest would violate, and this loop is
/// where that violation would show.
#[test]
fn crash_cuts_across_rolls_and_reuse_lose_no_acknowledged_record() {
    for seed in 1..=10u64 {
        let dev = Arc::new(MemBlockDevice::new());
        let store = block_on(LogStore::open_with(
            dev.clone(),
            Config { cache_cap: 1 << 20, segment_size: SEG },
        ))
        .expect("opens");
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");

        // Cuts 1..=19 across 19 groups: rolls start at group 8, the
        // first RETIREMENT (and its durable manifest) lands with group
        // 8's retention call, and the first REUSE (rename) is group 16's
        // roll — late seeds cut after renames, early ones before any.
        let cut = ((seed * 2) % 19) + 1;
        let mut acked_end = Lsn(0);
        let mut acked = Vec::new();
        let mut at = 0u64;
        for i in 1..=19u64 {
            let g = group_bytes(i, &[0xB0 + i as u8; 40], at);
            block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(at), &g, meta(i)))
                .expect("appends");
            let end = Lsn(at + g.len() as u64);
            block_on(store.wait_durable(&ctx, SCOPE, end)).expect("flushes");
            // The floor trails ONE group behind the ack: the last group
            // stays readable, everything before it retires. (The floor
            // is only as durable as its last retirement manifest —
            // early cuts regress it to 0 on recovery, which is the safe
            // direction: keep too much log, never lose any.)
            block_on(
                store.set_retained_from(
                    &ctx,
                    SCOPE,
                    RetentionHolder::PageStore { instance: 1 },
                    Lsn(at),
                ),
            )
            .expect("retention");
            acked_end = end;
            acked = g;
            at = end.0;
            if i == cut {
                break;
            }
        }

        dev.crash(0xFEED_0000 + seed);
        let revived = open_on(dev.clone());
        assert_eq!(
            revived.durable_lsn(SCOPE).expect("durable"),
            acked_end,
            "seed {seed}: every acknowledged record survived cuts across rolls and renames"
        );
        // The acked group replays byte-identical at the log's tail (the
        // recovered floor may keep MORE history than the live floor —
        // the safe direction).
        let span = cascade_telemetry::Span::noop();
        let ctx = test_ctx(&span, 0);
        let floor = revived.retained_floor(SCOPE).expect("floor");
        // A cut at or past group 8 means a retirement manifest (holder
        // included) was written before the crash — the floor is durable.
        // (This is the §5.6 precondition's tooth: skip the manifest
        // write and this assert fails.)
        if cut >= 8 {
            assert!(
                floor > Lsn(0),
                "seed {seed}: the retirement manifest made the floor durable"
            );
        }
        let back = block_on(revived.read_log(&ctx, SCOPE, floor, 1 << 20)).expect("reads");
        assert!(
            back.bytes.ends_with(&acked),
            "seed {seed}: the surviving group replays at the tail"
        );
        if floor > Lsn(0) {
            match block_on(revived.read_log(&ctx, SCOPE, Lsn(0), 1 << 20)) {
                Err(StoreError::Truncated { .. }) => {}
                other => panic!("seed {seed}: expected Truncated below the floor, got {other:?}"),
            }
        }
    }
}

/// C1 (02-storage review): the flusher rolls whenever a frame does not
/// fit, so a segment usually ends with unused space; recovery must carry
/// on into the next segment instead of calling the stream ended.
#[test]
fn a_partially_filled_segment_does_not_end_the_stream() {
    let dev = Arc::new(MemBlockDevice::new());
    let store = block_on(LogStore::open_with(dev.clone(), Config { cache_cap: 1 << 20, segment_size: SEG })).expect("opens");
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    let mut at = 0u64;
    // groups of ~6 KiB -> 8 KiB frames: 32 KiB segment holds ctrl(4K)+3x8K = 28K, 4th rolls with 4 KiB unused
    for i in 1..=6u64 {
        let g = group_bytes(i, &vec![0xC0 + i as u8; 6000], at);
        block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(at), &g, meta(i))).expect("append");
        at += g.len() as u64;
        block_on(store.wait_durable(&ctx, SCOPE, Lsn(at))).expect("durable");
    }
    let acked = Lsn(at);
    drop(store);
    let reopened = block_on(LogStore::open_with(dev.clone(), Config { cache_cap: 1 << 20, segment_size: SEG })).expect("reopens");
    assert_eq!(reopened.durable_lsn(SCOPE).expect("d"), acked, "acked log lost across a partial-segment roll");
}

/// C2 (02-storage review): one scope alone with a group over the 64 KiB
/// quantum used to plan an empty flush and fail its waiter with `Failed`.
#[test]
fn a_group_over_the_quantum_becomes_durable_alone() {
    let dev = Arc::new(MemBlockDevice::new());
    let store = block_on(LogStore::open(dev.clone())).expect("opens");
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    let g = group_bytes(1, &vec![0xAB; 100 * 1024], 0);
    block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &g, meta(1))).expect("append");
    let r = block_on(store.wait_durable(&ctx, SCOPE, Lsn(g.len() as u64)));
    assert!(r.is_ok(), "a 100 KiB mini-transaction under the 1 MiB cap must become durable: {r:?}");
}

fn group_in_epoch(xid: u64, body: &[u8], at: u64, epoch: u64) -> Vec<u8> {
    let ins = encode(
        &WalRecord::HeapInsert {
            xid,
            segment: SegmentId(1),
            cell: body.to_vec(),
        },
        Lsn(at),
        epoch,
    );
    let com = encode_with_flags(
        &WalRecord::CommitTxn {
            xid,
            commit_ts: Hlc(xid),
        },
        Lsn(at + ins.len() as u64),
        epoch,
        FLAG_GROUP_END,
    );
    let mut b = ins;
    b.extend(com);
    b
}

/// H1 (02-storage review): a failed frame fails EVERY scope on the stream
/// (§4.3 promise 7), and a reopened writer's frames — written after the
/// failure, in a fresh segment — survive a restart. Before the fix only
/// the frame's scopes failed, other scopes kept writing into a segment
/// recovery never reached, and those acknowledged frames were lost.
#[test]
fn a_failed_frame_fails_the_stream_and_writes_after_reopen_survive_restart() {
    const A: ScopeId = ScopeId(7);
    const B: ScopeId = ScopeId(8);
    let dev = Arc::new(MemBlockDevice::new());
    let store = open_on(dev.clone());
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    block_on(store.create_scope(&ctx, A, Epoch(1), KEY)).expect("scope a");
    block_on(store.create_scope(&ctx, B, Epoch(1), KEY)).expect("scope b");
    let a1 = group_in_epoch(1, &[0xA1; 40], 0, 1);
    let b1 = group_in_epoch(2, &[0xB1; 40], 0, 1);
    block_on(store.append(&ctx, A, Epoch(1), Lsn(0), &a1, meta(1))).expect("a1");
    block_on(store.wait_durable(&ctx, A, Lsn(a1.len() as u64))).expect("a1 durable");
    block_on(store.append(&ctx, B, Epoch(1), Lsn(0), &b1, meta(2))).expect("b1");
    block_on(store.wait_durable(&ctx, B, Lsn(b1.len() as u64))).expect("b1 durable");

    dev.inject_sync_failure();
    let a_lost = group_in_epoch(3, &[0xEE; 40], a1.len() as u64, 1);
    block_on(store.append(&ctx, A, Epoch(1), Lsn(a1.len() as u64), &a_lost, meta(3))).expect("staged");
    let failed = block_on(store.wait_durable(&ctx, A, Lsn((a1.len() + a_lost.len()) as u64)));
    assert!(matches!(failed, Err(StoreError::Failed { .. })), "{failed:?}");
    let b2 = group_in_epoch(4, &[0xB2; 40], b1.len() as u64, 1);
    assert!(
        matches!(
            block_on(store.append(&ctx, B, Epoch(1), Lsn(b1.len() as u64), &b2, meta(4))),
            Err(StoreError::Failed { .. })
        ),
        "the failure is stream-wide: scope B refuses too"
    );

    // Each writer reopens at a new epoch and writes again.
    let da = block_on(store.open_writer(&ctx, A, Epoch(2))).expect("a reopens");
    assert_eq!(da, Lsn(a1.len() as u64));
    let a2 = group_in_epoch(5, &[0xA2; 40], da.0, 2);
    block_on(store.append(&ctx, A, Epoch(2), da, &a2, meta(5))).expect("a2");
    block_on(store.wait_durable(&ctx, A, Lsn(da.0 + a2.len() as u64))).expect("a2 durable");
    let db = block_on(store.open_writer(&ctx, B, Epoch(2))).expect("b reopens");
    let b2 = group_in_epoch(6, &[0xB2; 40], db.0, 2);
    block_on(store.append(&ctx, B, Epoch(2), db, &b2, meta(6))).expect("b2");
    block_on(store.wait_durable(&ctx, B, Lsn(db.0 + b2.len() as u64))).expect("b2 durable");

    drop(store);
    dev.crash(0xF00D);
    let reopened = open_on(dev.clone());
    let mut want_a = a1.clone();
    want_a.extend_from_slice(&a2);
    assert_eq!(reopened.durable_lsn(A).expect("a"), Lsn(want_a.len() as u64));
    let back = block_on(reopened.read_log(&ctx, A, Lsn(0), 1 << 20)).expect("reads a");
    assert_eq!(back.bytes, want_a, "the reopened writer's frame survived; the failed one did not");
    assert_eq!(reopened.durable_lsn(B).expect("b"), Lsn((b1.len() + b2.len()) as u64));
}
