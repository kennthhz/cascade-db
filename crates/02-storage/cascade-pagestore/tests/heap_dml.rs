//! The heap-dml ingest suite (heap-dml design §11, S01–S05): records
//! 10–14 route by name, chain, count against the chain bound, and serve
//! as-of reads exactly as the replay oracle has them — the differential
//! law over the new family. The oracle replays through the same
//! primitives the store uses (`common::Reference::apply` →
//! `cascade_redo::apply_record`, D10).
//!
//! The scenario is deterministic: a type-5 era, then the switch, then
//! HOT and cross-page updates, a delete, the whole-chain-death prune,
//! vacuum, and slot reuse — every group a checkpoint.

mod common;

use std::sync::Arc;

use cascade_storage_api::fake::MemBlockDevice;
use cascade_storage_api::page_source::PageSource;
use cascade_storage_api::PageKey;
use cascade_types::{Hlc, Lsn, ScopeId, SegmentId, TxnId, VersionWord};
use cascade_page::encode_cell;
use cascade_storage_api::BlockDevice;
use cascade_pagestore::Config;
use cascade_wal_format::WalRecord;

use common::*;
use futures_lite::future::block_on;

const SEG: u32 = 1;

/// The store's page image at `key`, as of the log's end.
fn page_of<D: BlockDevice + 'static>(
    node: &Node<D>,
    scope: ScopeId,
    key: PageKey,
    at: Lsn,
) -> cascade_storage_api::PageImage {
    with_ctx(|ctx| {
        block_on(async {
            node.pages
                .get_page(ctx, scope, key, at)
                .await
                .expect("the page reads")
        })
    })
}

fn commit(xid: u64) -> WalRecord {
    WalRecord::CommitTxn {
        xid,
        commit_ts: Hlc(xid),
    }
}

/// A record-10 insert of a fresh cell at (page, slot).
fn insert10(xid: u64, page_no: u32, slot: u16, payload: &[u8]) -> WalRecord {
    WalRecord::HeapInsertV2 {
        xid,
        segment: SegmentId(SEG),
        page_no,
        slot,
        cell: encode_cell(VersionWord::uncommitted(TxnId(xid)), payload).expect("fits"),
    }
}

/// Record 11: the deleter stamp.
fn stamp11(xid: u64, page_no: u32, slot: u16, clear_next: bool) -> WalRecord {
    WalRecord::HeapStampDeleter {
        xid,
        segment: SegmentId(SEG),
        page_no,
        slot,
        xmax: VersionWord::uncommitted(TxnId(xid)).0,
        next_flags: 0,
        clear_next,
    }
}

/// Record 12: the chain relink (raw next word).
fn relink12(xid: u64, page_no: u32, slot: u16, next: u64) -> WalRecord {
    WalRecord::HeapRelink {
        xid,
        segment: SegmentId(SEG),
        page_no,
        slot,
        next,
    }
}

/// The full scenario of the design's §8: type-5 era, the switch, a HOT
/// update (one page), a cross-page update (two pages), a delete, the
/// whole-chain-death prune, vacuum, and slot reuse. Every group lands in
/// the reference; the caller picks the flush discipline.
#[allow(clippy::too_many_arguments)]
fn run_scenario<D: BlockDevice + 'static>(
    node: &Node<D>,
    scope: ScopeId,
    wl: &mut Workload,
    flush_between: bool,
    base: u32,
    seed_named: bool,
) {
    // --- The type-5 era: two rows on page 0 by the sequential-fill cursor.
    wl.push(node, scope, &[Row { segment: SegmentId(SEG), payload: b"row-one".to_vec() }])
        .expect("era-5 appends");
    wl.push(node, scope, &[Row { segment: SegmentId(SEG), payload: b"row-two".to_vec() }])
        .expect("era-5 appends");
    wl.checkpoint();
    if flush_between {
        flush(node, scope).expect("flushes");
    }

    // --- On a fresh base page the scenario seeds its own slots 0 and 1
    // by name (S03's era-5 rows live on other pages).
    if seed_named {
        wl.push_records(
            node,
            scope,
            &[
                insert10(9, base, 0, b"row-one-named"),
                insert10(9, base, 1, b"row-two-named"),
                commit(9),
            ],
        )
        .expect("named seed appends");
        wl.checkpoint();
    }

    // --- The switch: record 10 inserts v3 at (0, 2), by name.
    wl.push_records(node, scope, &[insert10(10, base, 2, b"v-three"), commit(10)])
        .expect("switch appends");
    wl.checkpoint();

    // --- The HOT update of the row at (0, 0): 11, 12, 10 — one group, one
    // page. The new version lands at slot 3; the root's link names it
    // HEAP_ONLY (law 1: same page).
    let hot_link = cascade_page::NextWord::chain(base, 3, cascade_page::NEXT_HEAP_ONLY).0;
    wl.push_records(
        node,
        scope,
        &[
            stamp11(11, base, 0, false),
            relink12(11, base, 0, hot_link),
            insert10(11, base, 3, b"v-two-of-row-one"),
            commit(11),
        ],
    )
    .expect("hot update appends");
    wl.checkpoint();

    // --- The cross-page update of the row at (0, 1): the new version
    // lives on page 1; the link carries NO HEAP_ONLY.
    let cross_link = cascade_page::NextWord::chain(base + 1, 0, 0).0;
    wl.push_records(
        node,
        scope,
        &[
            stamp11(12, base, 1, false),
            relink12(12, base, 1, cross_link),
            insert10(12, base + 1, 0, b"v-two-of-row-two"),
            commit(12),
        ],
    )
    .expect("cross-page update appends");
    wl.checkpoint();

    // --- The delete of the row at (0, 3) — the HOT update's own new
    // version: the stamp with clear_next ends the chain.
    wl.push_records(node, scope, &[stamp11(13, base, 3, true), commit(13)])
        .expect("delete appends");
    wl.checkpoint();

    // --- The whole-chain-death prune of page 0: the root's chain died
    // with slot 3, so the plan frees the root (0) and the dead tuple (3)
    // together; slot 1 survives as the cross-page stub root; slot 2
    // survives untouched.
    wl.push_records(
        node,
        scope,
        &[
            WalRecord::HeapPrune {
                xid: 14,
                segment: SegmentId(SEG),
                page_no: base,
                free: vec![0, 3],
                redirects: vec![],
                relink: vec![],
            },
            commit(14),
        ],
    )
    .expect("prune appends");
    wl.checkpoint();
    if flush_between {
        flush(node, scope).expect("flushes");
    }

    // --- Vacuum: the freed slots become Unused (record 14 twice).
    wl.push_records(
        node,
        scope,
        &[
            WalRecord::HeapSlotFree {
                xid: 15,
                segment: SegmentId(SEG),
                page_no: base,
                slot: 0,
            },
            WalRecord::HeapSlotFree {
                xid: 15,
                segment: SegmentId(SEG),
                page_no: base,
                slot: 3,
            },
            commit(15),
        ],
    )
    .expect("vacuum appends");
    wl.checkpoint();

    // --- Slot reuse: the next insert fills the Unused slot 0 without
    // growing the page (record 10 at a slot below slot_count).
    wl.push_records(node, scope, &[insert10(16, base, 0, b"reused"), commit(16)])
        .expect("reuse appends");
    wl.checkpoint();
    if flush_between {
        flush(node, scope).expect("flushes");
    }
}

/// S01 — the whole scenario ingested and never flushed: every page equals
/// the replay at the log's end and at every earlier checkpoint (as-of
/// reads through the chains).
#[test]
fn the_mixed_log_serves_the_replay_at_every_point_s01() {
    let node = boot(Arc::new(MemBlockDevice::new()), no_backpressure(64));
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D01);

    run_scenario(&node, SCOPE, &mut wl, false, 0, false);
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests everything");

    let compared = verify(&node, SCOPE, &wl.reference, wl.reference.end);
    assert!(compared >= 2, "both pages compared: {compared}");
    let checked = verify_history(&node, SCOPE, &wl.reference);
    assert!(checked >= 2, "as-of reads checked: {checked}");
    let stats = node.pages.stats(SCOPE).expect("the scope");
    assert_eq!(stats.ingested, wl.reference.end);
}

/// S02 — the same log with a flush between every phase: the same reads,
/// after the doublewrite and the manifest did their work.
#[test]
fn the_same_log_flushed_between_groups_s02() {
    let node = boot(Arc::new(MemBlockDevice::new()), no_backpressure(64));
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D02);

    run_scenario(&node, SCOPE, &mut wl, true, 0, false);
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests everything");

    let compared = verify(&node, SCOPE, &wl.reference, wl.reference.end);
    assert!(compared >= 2, "both pages compared: {compared}");
    let checked = verify_history(&node, SCOPE, &wl.reference);
    assert!(checked >= 2, "as-of reads checked: {checked}");
    let stats = node.pages.stats(SCOPE).expect("the scope");
    assert!(stats.materialized <= stats.ingested);
}

/// S03 — a scope that starts with type-5 inserts then switches: the
/// cursor serves the type-5 prefix by name thereafter; no record is
/// mis-routed (the pages say so, byte for byte).
#[test]
fn the_era_switch_never_misroutes_s03() {
    let node = boot(Arc::new(MemBlockDevice::new()), no_backpressure(64));
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D03);

    // Fill page 0 and spill onto page 1 in the type-5 era (big payloads
    // force the spill), then switch and work both pages by name.
    let big = vec![b'r'; 3000];
    for i in 0..4u64 {
        wl.push(
            &node,
            SCOPE,
            &[Row {
                segment: SegmentId(SEG),
                payload: {
                    let mut p = big.clone();
                    p[..8].copy_from_slice(&i.to_le_bytes());
                    p
                },
            }],
        )
        .expect("era-5 appends");
    }
    assert!(
        wl.reference.high(SegmentId(SEG)).unwrap() >= 1,
        "the era-5 rows span pages"
    );
    // The post-switch work lands on FRESH pages 4 and 5 — the scenario's
    // slots assume pages the era-5 spill never touched.
    run_scenario(&node, SCOPE, &mut wl, false, 4, true);
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests everything");
    verify(&node, SCOPE, &wl.reference, wl.reference.end);
    verify_history(&node, SCOPE, &wl.reference);
}

/// S04 — the chain bound counts every page record: a mixed-type group's
/// 11, 12, and 10 each count one, and the bound's inline flush fires
/// exactly when the next record would exceed it (D9).
#[test]
fn the_chain_bound_counts_every_record_s04() {
    let dev = Arc::new(MemBlockDevice::new());
    let config = Config {
        max_chain_records: 6,
        ..no_backpressure(64)
    };
    let node = boot(dev, config);
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D04);

    // A HOT group: exactly three page records (10, 11, 10), no commit —
    // nothing drains them yet.
    wl.push_records(
        &node,
        SCOPE,
        &[insert10(1, 0, 0, b"a"), stamp11(1, 0, 0, false), insert10(1, 0, 1, b"b")],
    )
    .expect("appends");
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests");
    let stats = node.pages.stats(SCOPE).expect("the scope");
    assert_eq!(stats.chain_records, 3, "three chained: 10, 11, 10 — one each");

    // Four more page records: the chain crosses the bound mid-ingest, so
    // the bound's inline flush drains it exactly there (D9's count: were
    // 11 uncounted, the flush would fire one record later).
    let hot_link = cascade_page::NextWord::chain(0, 2, cascade_page::NEXT_HEAP_ONLY).0;
    wl.push_records(
        &node,
        SCOPE,
        &[
            stamp11(2, 0, 0, false),
            relink12(2, 0, 0, hot_link),
            insert10(2, 0, 2, b"c"),
        ],
    )
    .expect("appends");
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests");
    let stats = node.pages.stats(SCOPE).expect("the scope");
    assert_eq!(stats.chain_records, 0, "the bound drained the chains mid-ingest");
    assert!(stats.materialized > Lsn(0), "the bound's flush materialized");
    assert_eq!(stats.ingested, wl.reference.end, "everything still ingested");
    verify(&node, SCOPE, &wl.reference, wl.reference.end);
}

/// S05 — a prune whose verdicts free space on the page the era-5 cursor
/// named: post-switch records still route by name, and a fresh type-5
/// scope's cursor is untouched by another scope's prune (D7).
#[test]
fn a_prune_never_disturbs_the_routing_laws_s05() {
    let node = boot(Arc::new(MemBlockDevice::new()), no_backpressure(64));
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D05);

    // The scenario prunes page 0 (the page the era-5 cursor named).
    run_scenario(&node, SCOPE, &mut wl, false, 0, false);
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests everything");
    verify(&node, SCOPE, &wl.reference, wl.reference.end);

    // Post-prune records still route by name: a new insert into the
    // reused slot and a fresh page both land where their records say.
    wl.push_records(
        &node,
        SCOPE,
        &[
            insert10(20, 0, 3, b"post-prune"),
            insert10(20, 2, 0, b"fresh-page"),
            commit(20),
        ],
    )
    .expect("post-prune appends");
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests");
    verify(&node, SCOPE, &wl.reference, wl.reference.end);
    let fresh = page_of(
        &node,
        SCOPE,
        PageKey {
            segment: SegmentId(SEG),
            page_no: 2,
        },
        wl.reference.end,
    );
    let view = cascade_page::PageView::parse(fresh.buf.as_slice().try_into().expect("page-sized")).expect("the fresh page parses");
    assert_eq!(view.slot_count(), 1, "record 10 opened page 2 by name");

    // A second scope still in its pure type-5 era: its cursor is its own,
    // and scope A's prune changed nothing about how scope B fills.
    create_scope(&node, ScopeId(8));
    let mut wl_b = Workload::new(0x0D06);
    for _ in 0..3u64 {
        wl_b.push(
            &node,
            ScopeId(8),
            &[Row {
                segment: SegmentId(SEG),
                payload: b"scope-b".to_vec(),
            }],
        )
        .expect("scope B appends");
    }
    catch_up(&node, ScopeId(8), wl_b.reference.end).expect("ingests");
    verify(&node, ScopeId(8), &wl_b.reference, wl_b.reference.end);
}

/// S08 — the aborted insert: a row created and deleted inside one never-
/// committed group. The page store applies BOTH records (redo is
/// transaction-blind; the engine's abort is a visibility fact, not a
/// page one), and a later committed prune removes the bytes — an aborted
/// row's bytes never leak into a served page past its prune.
#[test]
fn an_aborted_inserts_bytes_leave_with_the_prune_s08() {
    let node = boot(Arc::new(MemBlockDevice::new()), no_backpressure(64));
    create_scope(&node, SCOPE);
    let mut wl = Workload::new(0x0D08);

    // The never-committed group: the insert and its own delete. The last
    // record carries the group-end flag — and it is an ABORT, not a
    // commit. The store cannot tell; it applies both page records.
    let aborted = vec![
        insert10(30, 0, 0, b"never-visible"),
        stamp11(30, 0, 0, true),
        WalRecord::AbortTxn { xid: 30 },
    ];
    wl.push_records(&node, SCOPE, &aborted).expect("the aborted group appends");
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests");

    // The page shows the slot as the leader's image did: a live cell
    // whose deleter word is stamped and whose chain is cleared — the
    // engine's visibility rules keep it invisible; the bytes are there.
    let page = page_of(
        &node,
        SCOPE,
        PageKey {
            segment: SegmentId(SEG),
            page_no: 0,
        },
        wl.reference.end,
    );
    let view = cascade_page::PageView::parse(page.buf.as_slice().try_into().expect("sized"))
        .expect("parses");
    let st = view.slot_state(0).expect("state");
    assert!(matches!(st, cascade_page::SlotState::Live(_)), "the slot is still a live cell: {st:?}");
    let cell = view.cell(0).expect("the cell reads");
    assert_eq!(cell.xmax, VersionWord::uncommitted(TxnId(30)), "the deleter word is stamped");
    assert_eq!(cell.next, cascade_page::NextWord::NONE, "the chain is cleared");

    // The committed prune frees the slot; the bytes leave the page.
    wl.push_records(
        &node,
        SCOPE,
        &[
            WalRecord::HeapPrune {
                xid: 31,
                segment: SegmentId(SEG),
                page_no: 0,
                free: vec![0],
                redirects: vec![],
                relink: vec![],
            },
            commit(31),
        ],
    )
    .expect("the prune appends");
    catch_up(&node, SCOPE, wl.reference.end).expect("ingests");
    let page = page_of(
        &node,
        SCOPE,
        PageKey {
            segment: SegmentId(SEG),
            page_no: 0,
        },
        wl.reference.end,
    );
    let view = cascade_page::PageView::parse(page.buf.as_slice().try_into().expect("sized"))
        .expect("parses");
    assert!(
        matches!(
            view.slot_state(0),
            Ok(cascade_page::SlotState::Dead) | Ok(cascade_page::SlotState::Unused)
        ),
        "the prune parked the slot: {:?}",
        view.slot_state(0)
    );
    // No "never-visible" bytes anywhere in the cell region.
    let region = &page.buf.as_slice()[cascade_page::SLOTS_BASE + 2..];
    assert!(
        region.windows(13).all(|w| w != b"never-visible"),
        "the aborted row's bytes leaked into the served page"
    );
    // And after a flush whose chain ends AT the prune: the published
    // page_lsn metadata must match the image (review round Tasks 3-7,
    // finding 9 — the one shape whose metadata the committed tests never
    // exercised).
    flush(&node, SCOPE).expect("flushes");
    verify(&node, SCOPE, &wl.reference, wl.reference.end);
}
