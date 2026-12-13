//! M1 golden tests: the v3 layout is pinned byte for byte, v2 bytes still
//! decode (each treated as a group of one — S16), and unknown flag bits
//! refuse loudly. The literals here are one-way doors: changing the layout
//! means rewriting them deliberately, never accidentally.

use cascade_types::{Hlc, Lsn};
use cascade_wal_format::{
    decode, encode, encode_with_flags, walk, CRC_LEN, DecodeError, FLAG_GROUP_END, FORMAT_VERSION,
    HEADER_LEN, WalkError, WalRecord,
};

const COMMIT: WalRecord = WalRecord::CommitTxn {
    xid: 5,
    commit_ts: Hlc(0x1122_3344_5566_7788),
};

/// The v3 one-way door, pinned byte for byte: COMMIT at LSN 0x1000, epoch
/// 0, group-end set — payload_len, format_version, type, *flags*, reserved,
/// xid, lsn, epoch, packed commit_ts, in exactly these offsets (WP1 F3 as
/// amended by M1: the first reserved byte became the flags byte; the header
/// stays 36 bytes). The CRC is verified algorithmically over the pinned
/// prefix.
#[test]
fn v3_header_bytes_are_pinned_group_end_set() {
    let bytes = encode_with_flags(&COMMIT, Lsn(0x1000), 0, FLAG_GROUP_END);
    let expected: [u8; 44] = [
        // payload_len = 8; format_version = 3; type = COMMIT; flags = GROUP_END; reserved
        0x08, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x02, 0x01, 0x00, 0x00,
        // xid = 5
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // lsn = 0x1000
        0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // epoch = 0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // commit_ts LE
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
    ];
    assert_eq!(bytes.len(), HEADER_LEN + 8 + CRC_LEN);
    assert_eq!(
        bytes[..HEADER_LEN + 8],
        expected[..],
        "the v3 header layout is a one-way door — this literal is its lock"
    );
    let crc = u32::from_le_bytes(bytes[HEADER_LEN + 8..].try_into().expect("4 bytes"));
    assert_eq!(crc, crc32fast::hash(&bytes[..HEADER_LEN + 8]));
}

/// Plain `encode` emits flags 0: the interior records of a mini-transaction
/// carry no group-end (S16: the flag rides the *last* record of a group).
#[test]
fn plain_encode_leaves_the_flags_byte_zero() {
    let bytes = encode(&COMMIT, Lsn(0x1000), 0);
    assert_eq!(bytes[9], 0x00, "flags byte");
    assert_eq!(bytes[10..12], [0u8; 2], "the remaining reserved bytes");
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), FORMAT_VERSION);
}

/// The v2 golden, kept: hand-built v2 bytes (format_version = 2, the flags
/// position a reserved zero) still decode, and both the decoder and the
/// walker report them as a group of one — pre-S16 logs replay as if every
/// record ended its own mini-transaction.
#[test]
fn v2_golden_still_decodes_as_a_group_of_one() {
    let mut bytes: Vec<u8> = [
        // payload_len = 8; format_version = 2; type = COMMIT; reserved (3)
        0x08, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        // xid = 5
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // lsn = 0x1000
        0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // epoch = 0
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // commit_ts LE
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
    ]
    .into();
    let crc = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());

    let d = decode(&bytes).expect("v2 bytes decode");
    assert_eq!(d.format_version, 2);
    assert!(!d.group_end, "v2 records are groups of one");
    assert_eq!(d.lsn, 0x1000);
    assert_eq!(d.epoch, 0);
    match d.record {
        WalRecord::CommitTxn { xid, commit_ts } => {
            assert_eq!((xid, commit_ts.0), (5, 0x1122_3344_5566_7788));
        }
        other => panic!("wrong record: {other:?}"),
    }

    let f = walk(&bytes).expect("v2 bytes walk");
    assert_eq!(f.format_version, 2);
    assert!(!f.group_end);
    assert_eq!(f.total, bytes.len());
}

/// An unknown flag bit is a refusal, never a shrug: a producer writing
/// flags this decoder does not know cannot have its group semantics guessed
/// — treating an unknown word as "not a group end" risks splitting a
/// mini-transaction across a durability boundary (S16).
#[test]
fn unknown_flag_bits_refuse_on_decode_and_walk() {
    let mut bytes = encode_with_flags(&COMMIT, Lsn(0), 0, FLAG_GROUP_END);
    bytes[9] = 0b0000_0010; // bit 1: undefined in v3
    let n = bytes.len();
    let crc = crc32fast::hash(&bytes[..n - CRC_LEN]);
    bytes[n - CRC_LEN..].copy_from_slice(&crc.to_le_bytes());

    assert!(matches!(decode(&bytes), Err(DecodeError::Corruption)));
    assert!(matches!(walk(&bytes), Err(WalkError::UnknownFlags(0b10))));
}

/// A v3 stream ends its mini-transactions on group ends; stepping the
/// stream with the walker's `total` reports the flag on exactly the records
/// that carry it.
#[test]
fn group_end_rides_exactly_the_flagged_records() {
    let interior = encode(&COMMIT, Lsn(0), 0);
    let terminal = encode_with_flags(&COMMIT, Lsn(interior.len() as u64), 0, FLAG_GROUP_END);
    let mut stream = interior.clone();
    stream.extend_from_slice(&terminal);

    let first = walk(&stream).expect("first record walks");
    assert!(!first.group_end);
    let second = walk(&stream[first.total..]).expect("second record walks");
    assert!(second.group_end);
    assert_eq!(first.total + second.total, stream.len());
}

// ---------------------------------------------------------------------------
// The heap DML family: types 10–14 (heap H8). The payloads are one-way
// doors like the header above: field for field, little-endian, in these
// offsets.
// ---------------------------------------------------------------------------

use cascade_types::SegmentId;

/// F01a — HEAP_INSERT_V2's header fields are pinned: segment, page, slot
/// in the payload's first ten bytes, the cell verbatim after them.
#[test]
fn heap_insert_v2_bytes_are_pinned() {
    let cell = [0xAA, 0xBB, 0xCC];
    let rec = WalRecord::HeapInsertV2 {
        xid: 7,
        segment: SegmentId(3),
        page_no: 9,
        slot: 4,
        cell: cell.to_vec(),
    };
    let bytes = encode(&rec, Lsn(0x2000), 1);
    assert_eq!(bytes.len(), HEADER_LEN + 10 + 3 + CRC_LEN);
    assert_eq!(bytes[8], 10, "type byte");
    assert_eq!(&bytes[HEADER_LEN..HEADER_LEN + 4], &3u32.to_le_bytes(), "segment");
    assert_eq!(&bytes[HEADER_LEN + 4..HEADER_LEN + 8], &9u32.to_le_bytes(), "page");
    assert_eq!(&bytes[HEADER_LEN + 8..HEADER_LEN + 10], &4u16.to_le_bytes(), "slot");
    assert_eq!(&bytes[HEADER_LEN + 10..HEADER_LEN + 13], &cell[..], "cell verbatim");
}

/// F01b — HEAP_STAMP_DELETER's payload is pinned: 21 bytes (segment, page,
/// slot, deleter word, next-flags, clear byte).
#[test]
fn heap_stamp_deleter_bytes_are_pinned() {
    let rec = WalRecord::HeapStampDeleter {
        xid: 2,
        segment: SegmentId(1),
        page_no: 5,
        slot: 3,
        xmax: 0xA0B0,
        next_flags: 0x0003,
        clear_next: true,
    };
    let bytes = encode(&rec, Lsn(0x40), 1);
    assert_eq!(bytes.len(), HEADER_LEN + 21 + CRC_LEN);
    assert_eq!(bytes[8], 11, "type byte");
    assert_eq!(
        &bytes[HEADER_LEN..HEADER_LEN + 10],
        &1u32.to_le_bytes().iter().chain(&5u32.to_le_bytes()).chain(&3u16.to_le_bytes())
            .copied().collect::<Vec<u8>>()[..],
        "segment, page, slot",
    );
    assert_eq!(&bytes[HEADER_LEN + 10..HEADER_LEN + 18], &0xA0B0u64.to_le_bytes());
    assert_eq!(&bytes[HEADER_LEN + 18..HEADER_LEN + 20], &3u16.to_le_bytes());
    assert_eq!(bytes[HEADER_LEN + 20], 1, "clear_next");
}

/// F01c — HEAP_RELINK's payload is pinned: 18 bytes, every field's
/// position pinned (segment, page, slot, then the pointer word last —
/// review round 1, finding 3: a field reorder that kept the total and the
/// next word's offset would otherwise land undetected).
#[test]
fn heap_relink_bytes_are_pinned() {
    let rec = WalRecord::HeapRelink {
        xid: 2,
        segment: SegmentId(1),
        page_no: 5,
        slot: 3,
        next: 0x0004_0000_0007,
    };
    let bytes = encode(&rec, Lsn(0x60), 1);
    assert_eq!(bytes.len(), HEADER_LEN + 18 + CRC_LEN);
    assert_eq!(bytes[8], 12, "type byte");
    assert_eq!(&bytes[HEADER_LEN..HEADER_LEN + 4], &1u32.to_le_bytes(), "segment");
    assert_eq!(&bytes[HEADER_LEN + 4..HEADER_LEN + 8], &5u32.to_le_bytes(), "page");
    assert_eq!(&bytes[HEADER_LEN + 8..HEADER_LEN + 10], &3u16.to_le_bytes(), "slot");
    assert_eq!(&bytes[HEADER_LEN + 10..HEADER_LEN + 18], &0x0004_0000_0007u64.to_le_bytes());
}

/// F01d — HEAP_SLOT_FREE's payload is pinned: 10 bytes.
#[test]
fn heap_slot_free_bytes_are_pinned() {
    let rec = WalRecord::HeapSlotFree {
        xid: 2,
        segment: SegmentId(1),
        page_no: 5,
        slot: 3,
    };
    let bytes = encode(&rec, Lsn(0x80), 1);
    assert_eq!(bytes.len(), HEADER_LEN + 10 + CRC_LEN);
    assert_eq!(bytes[8], 14, "type byte");
    assert_eq!(&bytes[HEADER_LEN..HEADER_LEN + 4], &1u32.to_le_bytes(), "segment");
    assert_eq!(&bytes[HEADER_LEN + 4..HEADER_LEN + 8], &5u32.to_le_bytes(), "page");
    assert_eq!(&bytes[HEADER_LEN + 8..HEADER_LEN + 10], &3u16.to_le_bytes(), "slot");
}

/// F02 — round trip: every new type decodes to the record that encoded it.
#[test]
fn heap_dml_records_round_trip() {
    let records = vec![
        WalRecord::HeapInsertV2 {
            xid: 7,
            segment: SegmentId(3),
            page_no: 9,
            slot: 4,
            cell: vec![1, 2, 3, 4, 5],
        },
        WalRecord::HeapStampDeleter {
            xid: 7,
            segment: SegmentId(3),
            page_no: 9,
            slot: 4,
            xmax: 0x1234,
            next_flags: 0x0001,
            clear_next: false,
        },
        WalRecord::HeapRelink {
            xid: 7,
            segment: SegmentId(3),
            page_no: 9,
            slot: 4,
            next: 0x0005_0000_0002,
        },
        WalRecord::HeapPrune {
            xid: 7,
            segment: SegmentId(3),
            page_no: 9,
            free: vec![1, 3],
            redirects: vec![(0, 2)],
            relink: vec![(4, 0x0007_0000_0009)],
        },
        WalRecord::HeapSlotFree {
            xid: 7,
            segment: SegmentId(3),
            page_no: 9,
            slot: 3,
        },
    ];
    for rec in &records {
        let bytes = encode(rec, Lsn(0x100), 1);
        let decoded = decode(&bytes).expect("decodes");
        assert_eq!(&decoded.record, rec, "round trip");
        assert_eq!(decoded.total, bytes.len());
    }
}

/// F02b — HEAP_PRUNE's list arithmetic: the counts must add up exactly to
/// the payload, and the walker refuses a torn record.
#[test]
fn heap_prune_payload_layout_is_pinned() {
    let rec = WalRecord::HeapPrune {
        xid: 7,
        segment: SegmentId(1),
        page_no: 5,
        free: vec![1, 3, 4],
        redirects: vec![(0, 2)],
        relink: vec![],
    };
    let bytes = encode(&rec, Lsn(0x100), 1);
    // Payload = segment+page (8) + 3 counts (12) + 3 slots (6)
    //            + 1 pair (4) = 30; total = 36 + 30 + 4.
    assert_eq!(bytes.len(), HEADER_LEN + 30 + CRC_LEN);
    // The page identity leads the payload (pinned since review round 1,
    // finding 3: the counts' offsets say nothing about these bytes).
    assert_eq!(&bytes[HEADER_LEN..HEADER_LEN + 4], &1u32.to_le_bytes(), "segment");
    assert_eq!(&bytes[HEADER_LEN + 4..HEADER_LEN + 8], &5u32.to_le_bytes(), "page");
    // The counts, in order: free at +8, redirects at +18 (after the three
    // 2-byte free entries), relink at +22 (after the one 4-byte pair).
    assert_eq!(&bytes[HEADER_LEN + 8..HEADER_LEN + 12], &3u32.to_le_bytes());
    assert_eq!(&bytes[HEADER_LEN + 18..HEADER_LEN + 22], &1u32.to_le_bytes());
    assert_eq!(&bytes[HEADER_LEN + 26..HEADER_LEN + 30], &0u32.to_le_bytes());
    // The lists themselves, between the counts: three 2-byte free slots
    // at +12, then the one 4-byte redirect pair at +22.
    assert_eq!(&bytes[HEADER_LEN + 12..HEADER_LEN + 18], &[1, 0, 3, 0, 4, 0][..]);
    assert_eq!(&bytes[HEADER_LEN + 22..HEADER_LEN + 26], &[0, 0, 2, 0][..]);
}

/// F03 — damage, for EVERY new type one at a time (review round 1,
/// finding 2): a torn record, a bad CRC, and a CRC-valid unknown type byte
/// each refuse. The frame damages are frame-generic, but the design's F03
/// row says "each type" — so the loop runs the family, not one witness.
#[test]
fn heap_dml_damage_refuses() {
    let records = vec![
        WalRecord::HeapInsertV2 {
            xid: 7,
            segment: SegmentId(1),
            page_no: 5,
            slot: 3,
            cell: b"xy".to_vec(),
        },
        WalRecord::HeapStampDeleter {
            xid: 7,
            segment: SegmentId(1),
            page_no: 5,
            slot: 3,
            xmax: 0x42,
            next_flags: 1,
            clear_next: false,
        },
        WalRecord::HeapRelink {
            xid: 7,
            segment: SegmentId(1),
            page_no: 5,
            slot: 3,
            next: 0x42,
        },
        WalRecord::HeapPrune {
            xid: 7,
            segment: SegmentId(1),
            page_no: 5,
            free: vec![1],
            redirects: vec![(0, 1)],
            relink: vec![],
        },
        WalRecord::HeapSlotFree {
            xid: 7,
            segment: SegmentId(1),
            page_no: 5,
            slot: 3,
        },
    ];
    for rec in &records {
        let bytes = encode(rec, Lsn(0x100), 1);
        // Torn: truncated mid-payload.
        assert!(
            decode(&bytes[..bytes.len() - 2]).is_err(),
            "{rec:?}: a torn record refuses"
        );
        // The walker names the truncation.
        assert!(
            matches!(walk(&bytes[..bytes.len() - 2]), Err(WalkError::Truncated)),
            "{rec:?}: the walker names the truncation"
        );
        // Bad CRC: flip one byte.
        let mut bad = bytes.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        assert!(decode(&bad).is_err(), "{rec:?}: a bad CRC refuses");
        // Unknown type: an unallocated byte in the family (15). The CRC
        // covers the type byte, so the damaged record must be re-stamped
        // to reach the type dispatch — what this isolates is the refusal
        // being *named*, not the CRC catching the flip.
        let mut unknown = bytes.clone();
        unknown[8] = 15;
        let n = unknown.len();
        let crc = crc32fast::hash(&unknown[..n - CRC_LEN]);
        unknown[n - CRC_LEN..].copy_from_slice(&crc.to_le_bytes());
        assert!(
            matches!(decode(&unknown), Err(DecodeError::UnknownRecordType(15))),
            "{rec:?}: an unknown type refuses, named"
        );
    }
}

/// A CRC-valid HEAP_PRUNE whose counts disagree with its payload refuses
/// (review round 1, finding 2): the exact-end check on the relink list is
/// what makes verdict-dropping impossible — the discriminator is a record
/// whose counts all read zero while ten verdict bytes trail. Weaken the
/// check from `!=` to `>` and this test fails: the trailing relink entry
/// would be silently dropped from a buggy encoder's prune instead of
/// refusing.
#[test]
fn a_prune_whose_counts_disagree_with_its_payload_refuses() {
    // Encode a real prune with one relink entry (payload 8 + 12 + 10 = 30),
    // then set its relink_count field to zero and re-stamp the CRC: a
    // CRC-valid record claiming empty lists while carrying an entry.
    let rec = WalRecord::HeapPrune {
        xid: 7,
        segment: SegmentId(1),
        page_no: 5,
        free: vec![],
        redirects: vec![],
        relink: vec![(3, 0xAB)],
    };
    let mut bytes = encode(&rec, Lsn(0x100), 1);
    assert_eq!(bytes.len(), HEADER_LEN + 30 + CRC_LEN, "test sanity");
    // relink_count sits at payload +16..+20 (after segment, page, and the
    // three counts; free and redirects are empty here).
    let lc = HEADER_LEN + 16;
    assert_eq!(&bytes[lc..lc + 4], &1u32.to_le_bytes(), "test sanity: count is 1");
    bytes[lc..lc + 4].copy_from_slice(&0u32.to_le_bytes());
    let n = bytes.len();
    let crc = crc32fast::hash(&bytes[..n - CRC_LEN]);
    bytes[n - CRC_LEN..].copy_from_slice(&crc.to_le_bytes());
    // The counts say "nothing follows"; ten bytes do. Refuse — never a
    // prune that quietly lost a relink.
    assert!(
        matches!(decode(&bytes), Err(DecodeError::Corruption)),
        "counts that disagree with the payload are corruption"
    );
}

/// The clear_next byte is canonical — exactly 0 or 1 (round-2 review,
/// finding 6). A CRC-valid STAMP_DELETER carrying 7 in the boolean byte
/// refuses as corruption instead of normalizing to `true`: the crate's
/// strictness law leaves the family no non-canonical byte.
#[test]
fn a_stamp_deleter_with_a_non_canonical_clear_byte_refuses() {
    let rec = WalRecord::HeapStampDeleter {
        xid: 7,
        segment: SegmentId(1),
        page_no: 5,
        slot: 3,
        xmax: 0x42,
        next_flags: 1,
        clear_next: true,
    };
    let mut bytes = encode(&rec, Lsn(0x100), 1);
    let clear = HEADER_LEN + 20;
    assert_eq!(bytes[clear], 1, "test sanity: clear_next canonical");
    bytes[clear] = 7;
    let n = bytes.len();
    let crc = crc32fast::hash(&bytes[..n - CRC_LEN]);
    bytes[n - CRC_LEN..].copy_from_slice(&crc.to_le_bytes());
    assert!(
        matches!(decode(&bytes), Err(DecodeError::Corruption)),
        "a non-canonical boolean byte disagrees with the type's shape"
    );
}
