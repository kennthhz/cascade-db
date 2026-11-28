//! §5.3 gates: the recent-log cache is bounded, and bounding it never
//! bounds the law. The re-send identity check (§4.3 promise 3) must hold
//! for EVERY durable byte — inside the cache it compares against the
//! cache, past the cap it verifies against the DEVICE through the extent
//! index — so the cap bounds memory, never the promise.

use std::sync::Arc;

use cascade_logstore::{Config, LogStore};
use cascade_storage_api::fake::{test_ctx, MemBlockDevice};
use cascade_storage_api::log_sink::LogSink;
use cascade_storage_api::log_source::LogSource;
use cascade_storage_api::scope_admin::LogScopes;
use cascade_storage_api::{AppendMeta, KeyRef, StoreError};
use cascade_types::{Epoch, Hlc, Lsn, ScopeId, SegmentId};
use cascade_wal_format::{encode, encode_with_flags, WalRecord, FLAG_GROUP_END};
use futures_lite::future::block_on;

const SCOPE: ScopeId = ScopeId(7);
const KEY: KeyRef = KeyRef { key_id: 1 };

fn meta(ts: u64) -> AppendMeta {
    AppendMeta {
        max_commit_ts: Some(Hlc(ts)),
        writer_durable: Lsn(0),
    }
}

/// One mini-transaction at `at`: heap insert carrying `body` + commit,
/// group end on the commit (S16).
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

fn open_small() -> Arc<LogStore<MemBlockDevice>> {
    let store = block_on(LogStore::open_with(
        Arc::new(MemBlockDevice::new()),
        Config { cache_cap: 64, segment_size: 1 << 20 },
    ))
    .expect("opens");
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    block_on(store.create_scope(&ctx, SCOPE, Epoch(1), KEY)).expect("scope");
    store
}

fn append_all(store: &LogStore<MemBlockDevice>, groups: &[Vec<u8>]) -> Lsn {
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    let mut at = Lsn(0);
    for (i, g) in groups.iter().enumerate() {
        block_on(store.append(&ctx, SCOPE, Epoch(1), at, g, meta(i as u64 + 1)))
            .expect("appends");
        at = Lsn(at.0 + g.len() as u64);
    }
    block_on(store.wait_durable(&ctx, SCOPE, at)).expect("flushes");
    at
}

#[test]
fn the_cache_trims_and_the_law_survives_the_trim() {
    let store = open_small();
    // Three groups; a 64-byte cap holds only the tail — the older groups
    // are evicted from the cache (but remain on the device and in the
    // extent index).
    let mut groups = Vec::new();
    let mut at = 0u64;
    for i in 0..3u64 {
        let g = group_bytes(i + 1, &[0xAA + i as u8; 40], at);
        at += g.len() as u64;
        groups.push(g);
    }
    let end = append_all(&store, &groups);

    // The trim actually happened: the cache no longer covers the start.
    let cache_from = store.recent_cache_from(SCOPE).expect("scope");
    assert!(cache_from > Lsn(0), "the 64-byte cap must have trimmed");
    assert!(cache_from <= store.durable_lsn(SCOPE).expect("durable"));
    assert_eq!(store.durable_lsn(SCOPE).expect("durable"), end);

    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);

    let mut whole = Vec::new();
    for g in &groups {
        whole.extend_from_slice(g);
    }
    block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &whole, meta(9)))
        .expect("an identical re-send of the WHOLE history is accepted");

    // Promise 3, past the cache: re-send the oldest (evicted) group
    // RE-ENCODED with different content — valid framing, different bytes
    // (flipping a raw byte would fail the framing check before the
    // identity check ever runs). The device verification must refuse it.
    // (This is the mutation discriminator: break the fallback and this
    // assert fails as a wrongly-accepted re-send.)
    let mut forged = Vec::new();
    forged.extend_from_slice(&group_bytes(1, &[0xDE; 40], 0));
    for g in &groups[1..] {
        forged.extend_from_slice(g);
    }
    match block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &forged, meta(10))) {
        Err(StoreError::Conflict { at }) => assert_eq!(at, Lsn(0)),
        Err(e) => panic!("expected Conflict for a forged evicted region, got {e:?}"),
        Ok(()) => panic!("a forged re-send of an evicted region must be refused"),
    }

    // And a re-encoded group in the CACHED tail region is refused by the
    // cache comparison itself.
    let mut forged_tail = Vec::new();
    for g in &groups[..2] {
        forged_tail.extend_from_slice(g);
    }
    forged_tail.extend_from_slice(&group_bytes(3, &[0xEE; 40], groups[0].len() as u64 + groups[1].len() as u64));
    match block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &forged_tail, meta(11))) {
        Err(StoreError::Conflict { .. }) => {}
        Err(e) => panic!("expected Conflict for a forged cached region, got {e:?}"),
        Ok(()) => panic!("a forged re-send of the cached tail must be refused"),
    }
}

#[test]
fn trimming_never_touches_serving_or_the_staged_region() {
    let store = open_small();
    let mut groups = Vec::new();
    let mut at = 0u64;
    for i in 0..3u64 {
        let g = group_bytes(i + 1, &[0x11 + i as u8; 40], at);
        at += g.len() as u64;
        groups.push(g);
    }
    append_all(&store, &groups);

    // Serving the trimmed history still works (the extent index owns it).
    let span = cascade_telemetry::Span::noop();
    let ctx = test_ctx(&span, 0);
    let chunk = block_on(store.read_log(&ctx, SCOPE, Lsn(0), 1 << 20)).expect("reads");
    assert_eq!(chunk.start, Lsn(0));
    assert_eq!(chunk.end, store.durable_lsn(SCOPE).expect("durable"));

    // The staged region's identity check is untouched by the trim:
    // stage a new group, then re-send [history + staged) — identical is
    // accepted; one flipped staged byte is a Conflict.
    let staged = group_bytes(99, &[0x77; 40], at);
    block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(at), &staged, meta(20)))
        .expect("stages");
    let mut resend = Vec::new();
    for g in &groups {
        resend.extend_from_slice(g);
    }
    resend.extend_from_slice(&staged);
    block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &resend, meta(21)))
        .expect("identical staged overlap accepted");

    let mut forged = Vec::new();
    for g in &groups {
        forged.extend_from_slice(g);
    }
    // The staged group, re-encoded with different content: valid framing,
    // different bytes — the staged-region comparison must refuse it.
    forged.extend_from_slice(&group_bytes(99, &[0x88; 40], at));
    match block_on(store.append(&ctx, SCOPE, Epoch(1), Lsn(0), &forged, meta(22))) {
        Err(StoreError::Conflict { .. }) => {}
        Err(e) => panic!("expected Conflict for a forged staged group, got {e:?}"),
        Ok(()) => panic!("a forged staged group must be refused"),
    }
}
