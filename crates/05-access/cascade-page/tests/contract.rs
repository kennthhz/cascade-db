//! T1.5: the F2 cell contract as an executable spec (WP1 doc + the crate's
//! doc comments are the contract; these tests pin it). The laws: the
//! standalone codec (`encode_cell`/`parse_cell`) matches what `append_cell`
//! lays down, the u16 ceiling is exact, parse inverts encode on the whole
//! sampled domain, parse is structural-only (version words stay opaque),
//! fresh cells are live and chain-end, and the mutators stamp and read
//! back through the page.

use cascade_page::{
    PrunePlan, NEXT_XMAX_LOCK_ONLY, SLOTS_BASE, SLOT_DEAD, SLOT_REDIRECT, SLOT_UNUSED, SlotState,
    encode_cell, is_initialized, parse_cell, NextWord, PageError, PageMut, PageView, CELL_FIXED,
    NEXT_HAS_NEXT, NEXT_HAS_TOAST, NEXT_HEAP_ONLY,
};
use cascade_types::{Hlc, PAGE_SIZE, VersionWord as VW, TxnId};

/// Deterministic xorshift64\* — reproducible samples, no dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// A sampled payload of `len` pseudo-random bytes.
fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut r = Rng::new(seed);
    (0..len).map(|_| r.below(256) as u8).collect()
}

/// The layout law, pinned byte for byte: `[len u16 LE][xmin u64 LE]
/// [xmax u64 LE = 0][next u64 LE = 0][payload]` — length counts the whole
/// cell, xmax/next zero for a fresh cell.
#[test]
fn encode_cell_layout_is_pinned() {
    let b = encode_cell(VW::uncommitted(TxnId(7)), b"xy").expect("fits");
    assert_eq!(b.len(), CELL_FIXED + 2);
    let mut want = Vec::new();
    want.extend_from_slice(&((CELL_FIXED + 2) as u16).to_le_bytes());
    want.extend_from_slice(&(TxnId(7).0 | (1 << 63)).to_le_bytes());
    want.extend_from_slice(&0u64.to_le_bytes());
    want.extend_from_slice(&0u64.to_le_bytes());
    want.extend_from_slice(b"xy");
    assert_eq!(b, want, "the cell layout is a one-way door");
}

/// The ceiling law: a cell must fit `u16::MAX` bytes total, so the largest
/// legal payload is exactly `u16::MAX - CELL_FIXED` — one byte more
/// refuses, by name.
#[test]
fn the_u16_ceiling_is_exact() {
    let max = u16::MAX as usize - CELL_FIXED;
    assert!(
        encode_cell(VW::EMPTY, &payload(0xB01, max)).is_ok(),
        "{max}-byte payload is exactly at the ceiling"
    );
    assert!(
        matches!(
            encode_cell(VW::EMPTY, &payload(0xB02, max + 1)),
            Err(PageError::CellTooLarge)
        ),
        "one byte past the ceiling refuses"
    );
}

/// The inverse law: parse inverts encode across the whole sampled domain —
/// every payload size class (empty, sub-fixed, at/around CELL_FIXED, large,
/// at-ceiling) and both version-word classes, words and payload exact.
#[test]
fn parse_inverts_encode_everywhere_sampled() {
    let mut r = Rng::new(0xB03);
    let sizes = [0usize, 1, 25, 26, 27, 255, 4096, u16::MAX as usize - CELL_FIXED];
    let xmins = [
        VW::uncommitted(TxnId(1)),
        VW::uncommitted(TxnId((1 << 63) - 1)),
        VW::committed(Hlc(0x1234_5678_9ABC)),
    ];
    for (i, &len) in sizes.iter().enumerate() {
        let p = payload(0xB04 + i as u64, len);
        for xmin in xmins {
            let cell = encode_cell(xmin, &p).expect("fits");
            assert_eq!(cell.len(), CELL_FIXED + len);
            let c = parse_cell(&cell).expect("parses");
            assert_eq!(c.xmin, xmin);
            assert_eq!(c.xmax, VW::EMPTY, "fresh cells are live");
            assert_eq!(c.next, NextWord::NONE, "fresh cells end their chain");
            assert_eq!(c.payload, &p[..], "payload verbatim at len {len}");
        }
        let _ = r.next_u64(); // keep the helper exercised for reproducibility
    }
}

/// The structural-refusal matrix: shorter than the fixed part, a length
/// prefix that disagrees with the byte count in either direction.
#[test]
fn parse_refuses_malformed_cells() {
    // 25 bytes — one below the fixed part.
    assert!(matches!(
        parse_cell(&payload(0xB05, CELL_FIXED - 1)),
        Err(PageError::Malformed(_))
    ));
    // Declared length short of the actual bytes.
    let mut b = encode_cell(VW::EMPTY, b"abcd").expect("fits");
    b.extend_from_slice(&[0xEE]); // trailing byte the prefix doesn't know
    assert!(matches!(parse_cell(&b), Err(PageError::Malformed(_))));
    // Declared length past the actual bytes: trim the tail.
    let mut b = encode_cell(VW::EMPTY, b"abcd").expect("fits");
    b.pop();
    assert!(matches!(parse_cell(&b), Err(PageError::Malformed(_))));
    // Empty input.
    assert!(matches!(parse_cell(&[]), Err(PageError::Malformed(_))));
}

/// The opacity law (invariant 3): parse never interprets version words —
/// any raw u64 decodes through, semantics are the visibility layer's.
#[test]
fn version_words_stay_opaque_through_parse() {
    let mut cell = encode_cell(VW::EMPTY, b"opaque").expect("fits");
    // Overwrite xmax (bytes 10..18) and next (18..26) with garbage words.
    cell[10..18].copy_from_slice(&0xDEAD_BEEF_1234_5678u64.to_le_bytes());
    cell[18..26].copy_from_slice(&0xFEED_FACE_8765_4321u64.to_le_bytes());
    let c = parse_cell(&cell).expect("garbage words still parse — structural only");
    assert_eq!(c.xmax, VW::from_raw(0xDEAD_BEEF_1234_5678));
    assert_eq!(c.next, NextWord::from_raw(0xFEED_FACE_8765_4321));
    assert_eq!(c.payload, b"opaque");
}

/// The byte-identity seam (WP1 F3's "verbatim"): a cell encoded standalone
/// parses to exactly what `append_cell` lays into a real page for the same
/// inputs — the producer-side and reader-side views of one format.
#[test]
fn standalone_cells_match_the_in_page_cell() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let p = payload(0xB06, 64);
    let slot = page.append_cell(VW::uncommitted(TxnId(9)), &p).expect("fits");
    let view: PageView<'_> = page.view().expect("initialized page views");
    let in_page = view.cell(slot as usize).expect("the appended cell");
    let encoded = encode_cell(VW::uncommitted(TxnId(9)), &p).expect("fits");
    let standalone = parse_cell(&encoded).expect("parses");
    assert_eq!(in_page.xmin, standalone.xmin);
    assert_eq!(in_page.xmax, standalone.xmax);
    assert_eq!(in_page.next, standalone.next);
    assert_eq!(in_page.payload, standalone.payload);
}

/// The §12 delete/update mechanics at the format level: `set_xmax` and
/// `set_next` stamp through the page and read back; `NONE` restores
/// chain-end; a clear `HAS_NEXT` makes the rest of the word ignorable.
#[test]
fn mutators_stamp_through_the_page_and_read_back() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let slot = page.append_cell(VW::uncommitted(TxnId(3)), b"row").expect("fits");

    page.set_xmax(slot, VW::committed(Hlc(0x4242))).expect("live slot");
    page.set_next(slot, NextWord::chain(5, 1, NEXT_HAS_TOAST))
        .expect("live slot");
    let view = page.view().expect("views");
    let c = view.cell(slot as usize).expect("cell");
    assert_eq!(c.xmax, VW::committed(Hlc(0x4242)));
    assert_eq!(c.next, NextWord::chain(5, 1, NEXT_HAS_TOAST));
    assert_eq!(c.next.page_no(), 5);
    assert_eq!(c.next.slot(), 1);
    // chain() implies HAS_NEXT by construction — without that bit the whole
    // word is ignored, so a chain constructor that left it clear would build
    // words no reader would follow.
    assert_eq!(c.next.flags(), NEXT_HAS_TOAST | NEXT_HAS_NEXT);
    assert!(c.next.has_next());

    // Back to chain-end: NONE is the encoded zero, and without HAS_NEXT
    // set the remaining bits are ignored by construction.
    page.set_next(slot, NextWord::NONE).expect("live slot");
    let view = page.view().expect("views");
    assert_eq!(view.cell(slot as usize).expect("cell").next, NextWord::NONE);
    assert!(!NextWord::from_raw(0xABCD).has_next(), "no HAS_NEXT bit");
    // Flags live in word bits 48..63 — a raw word must carry the flag
    // inside the flags field, not in the slot bits below it.
    assert!(
        NextWord::from_raw((NEXT_HAS_NEXT as u64) << 48).has_next(),
        "HAS_NEXT set in the flags field"
    );
    assert!(
        !NextWord::from_raw(NEXT_HAS_NEXT as u64).has_next(),
        "the same bit at the bottom of the word is a slot bit, not a flag"
    );

    // The deleter word survives independent of the chain word.
    let view = page.view().expect("views");
    assert_eq!(
        view.cell(slot as usize).expect("cell").xmax,
        VW::committed(Hlc(0x4242))
    );
}

/// Stamping a nonexistent slot is a programmer error, refused loudly.
#[test]
#[should_panic]
fn set_xmax_refuses_an_out_of_range_slot() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let _ = page.set_xmax(99, VW::committed(Hlc(1)));
}

/// A never-written page says so, by name.
#[test]
fn fresh_pages_are_uninitialized() {
    let buf = [0u8; PAGE_SIZE];
    assert!(!is_initialized(&buf));
    assert!(matches!(
        PageView::parse(&buf),
        Err(PageError::Uninitialized)
    ));
}

/// The D1 slot-state machine at the format level (P01): markers live in
/// the slot array's high bits, parse accepts them (with the redirect
/// target validated live and in range), `slots()` reports the states,
/// `cell()` refuses each marker by name, `iter()` stays live-only, and
/// the slot-taking mutators refuse markers instead of reading a marker
/// word as an offset (which would point past the page).
#[test]
fn slot_states_parse_report_and_refuse_p01() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    for i in 0..3u64 {
        page.append_cell(VW::uncommitted(TxnId(100 + i)), &[b'r'; 4][..])
            .expect("fits");
    }
    // Mark the states by hand: slot 1 Dead, slot 2 a redirect at slot 0.
    // The bytes are the D1 encoding, pinned here as raw slot words.
    let slot_word = |i: usize| SLOTS_BASE + 2 * i;
    buf[slot_word(1)..slot_word(1) + 2].copy_from_slice(&SLOT_DEAD.to_le_bytes());
    buf[slot_word(2)..slot_word(2) + 2]
        .copy_from_slice(&SLOT_REDIRECT.to_le_bytes());

    // Parse accepts markers; the states read back exactly as written.
    let view = PageView::parse(&buf).expect("markers parse");
    let states: Vec<(u16, SlotState)> = view.slots().collect();
    // Slot 0's offset is pinned concretely: three 30-byte cells grow down
    // from the tail, so slot 0 lives at 8192 - 30 = 8162. (The old form
    // Live(x == Live(x).encode()) was a tautology — review round 1,
    // finding 9.)
    assert_eq!(
        states,
        vec![
            (0, SlotState::Live((PAGE_SIZE - 30) as u16)),
            (1, SlotState::Dead),
            (2, SlotState::Redirect(0)),
        ]
    );

    // The live cell reads through; each marker refuses by name — never a
    // marker word reinterpreted as an offset.
    assert_eq!(view.cell(0).expect("live").payload, &[b'r'; 4][..]);
    assert!(
        matches!(
            view.cell(1),
            Err(PageError::SlotNotLive { slot: 1, state: SlotState::Dead })
        ),
        "Dead refuses by name"
    );
    assert!(
        matches!(
            view.cell(2),
            Err(PageError::SlotNotLive {
                slot: 2,
                state: SlotState::Redirect(0)
            })
        ),
        "Redirect refuses by name, target named"
    );

    // iter() stays live-only: exactly slot 0's cell.
    let live: Vec<_> = view.iter().collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].payload, &[b'r'; 4][..]);

    // The mutators refuse markers too (a marker misread as an offset would
    // be a wild write at ~0xC000 past the header).
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    assert!(matches!(
        page.set_xmax(1, VW::committed(Hlc(1))),
        Err(PageError::SlotNotLive { slot: 1, state: SlotState::Dead })
    ));
    assert!(matches!(
        page.set_next(2, NextWord::NONE),
        Err(PageError::SlotNotLive {
            slot: 2,
            state: SlotState::Redirect(0)
        })
    ));
}

/// Parse's redirect-target validation (P01's structural half): a redirect
/// at an out-of-range target, at a marker, or an illegal marker encoding
/// each refuse the whole image. A redirect at a Dead slot is as malformed
/// as one at a nonexistent slot — both would send reads at no storage.
#[test]
fn parse_refuses_broken_markers_p01() {
    let build = |slot1: u16, slot2: u16| {
        let mut buf = [0u8; PAGE_SIZE];
        let mut page = PageMut::init(&mut buf);
        for _ in 0..2 {
            page.append_cell(VW::uncommitted(TxnId(1)), b"row").expect("fits");
        }
        buf[SLOTS_BASE..SLOTS_BASE + 2].copy_from_slice(&slot1.to_le_bytes());
        buf[SLOTS_BASE + 2..SLOTS_BASE + 4].copy_from_slice(&slot2.to_le_bytes());
        buf
    };
    // Redirect target out of range (slot_count is 2).
    let buf = build(SLOT_DEAD, SLOT_REDIRECT | 9);
    assert!(matches!(
        PageView::parse(&buf),
        Err(PageError::Malformed("redirect target out of range"))
    ));
    // Redirect-to-self: the slot's own raw word IS the marker, so the
    // target reads as a marker — refused like any redirect at non-storage
    // (round 2, finding 4).
    let self_redirect = |slot2: u16| {
        let mut buf = [0u8; PAGE_SIZE];
        let mut page = PageMut::init(&mut buf);
        for _ in 0..2 {
            page.append_cell(VW::uncommitted(TxnId(1)), b"row").expect("fits");
        }
        // Slot 1 points at itself with the marker word; slot 0 stays live
        // so the only defect is the self-redirect.
        buf[SLOTS_BASE + 2..SLOTS_BASE + 4].copy_from_slice(&slot2.to_le_bytes());
        buf
    };
    let buf = self_redirect(SLOT_REDIRECT | 1);
    assert!(matches!(
        PageView::parse(&buf),
        Err(PageError::Malformed("redirect target is not a live cell"))
    ));

    // Redirect target is itself a marker (redirect-to-redirect, and
    // redirect-to-Dead — same refusal, same reason).
    let buf = build(SLOT_DEAD, SLOT_REDIRECT | 1);
    assert!(matches!(
        PageView::parse(&buf),
        Err(PageError::Malformed("redirect target is not a live cell"))
    ));
    let buf = build(SLOT_UNUSED, SLOT_REDIRECT);
    assert!(matches!(
        PageView::parse(&buf),
        Err(PageError::Malformed("redirect target is not a live cell"))
    ));
    // Illegal encodings: stray low bits in a marker word lose their bits
    // to a refusal, never to a silently reinterpreted state.
    for bad in [0xC001u16, 0xD000, 0xE001, 0xFFFF] {
        let buf = build(bad, SLOT_REDIRECT);
        assert!(
            PageView::parse(&buf).is_err(),
            "slot word {bad:#06x} is not a legal offset or marker"
        );
    }
}

/// Slot reuse without growth (P04): `append_into` fills an `Unused` slot,
/// keeps `slot_count` and the slot's index, carves the cell from the tail
/// region — and refuses a Live slot (a live row must never be silently
/// aliased onto) and an out-of-range slot by name.
#[test]
fn append_into_reuses_only_unused_slots_p04() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let a = page.append_cell(VW::uncommitted(TxnId(1)), b"first").expect("fits");
    let b = page.append_cell(VW::uncommitted(TxnId(2)), b"second").expect("fits");
    let slot_count = page.view().expect("views").slot_count();

    // Retire slot `a` (the vacuum-released state) and reuse it.
    buf[SLOTS_BASE + 2 * a as usize..SLOTS_BASE + 2 * a as usize + 2]
        .copy_from_slice(&SLOT_UNUSED.to_le_bytes());
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    let free_before = page.free_bytes();
    page.append_into(a, VW::uncommitted(TxnId(9)), b"reused").expect("fits");

    // No growth: same slot count, same indices; the cell reads back from
    // the tail region; free space shrank by exactly the cell's bytes.
    let view = page.view().expect("views");
    assert_eq!(view.slot_count(), slot_count);
    assert!(
        matches!(view.slot_state(a as usize), Ok(SlotState::Live(_))),
        "reused slot is live again"
    );
    let c = view.cell(a as usize).expect("cell");
    assert_eq!(c.xmin, VW::uncommitted(TxnId(9)));
    assert_eq!(c.payload, b"reused");
    assert_eq!(view.cell(b as usize).expect("cell").payload, b"second");
    assert_eq!(free_before - page.free_bytes(), cascade_page::CELL_FIXED + 6);

    // A live slot refuses reuse, by name.
    assert!(matches!(
        page.append_into(b, VW::uncommitted(TxnId(3)), b"x"),
        Err(PageError::SlotNotFree { slot, state: SlotState::Live(_) }) if slot == b
    ));
    // A marker slot refuses reuse (only vacuum may take Dead → Unused).
    buf[SLOTS_BASE + 2 * b as usize..SLOTS_BASE + 2 * b as usize + 2]
        .copy_from_slice(&SLOT_DEAD.to_le_bytes());
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    assert!(matches!(
        page.append_into(b, VW::uncommitted(TxnId(3)), b"x"),
        Err(PageError::SlotNotFree { slot, state: SlotState::Dead }) if slot == b
    ));
    // A redirect marker refuses reuse too — the case round 2 flagged as
    // the silently dangerous one: reusing a redirecting slot would orphan
    // every index entry resolving through it (target reachable, pointer
    // gone). The refusal must stay pinned.
    buf[SLOTS_BASE + 2 * b as usize..SLOTS_BASE + 2 * b as usize + 2]
        .copy_from_slice(&SLOT_REDIRECT.to_le_bytes());
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    assert!(matches!(
        page.append_into(b, VW::uncommitted(TxnId(3)), b"x"),
        Err(PageError::SlotNotFree {
            slot,
            state: SlotState::Redirect(0)
        }) if slot == b
    ));
    // An out-of-range slot refuses as data (diagnosable, not a panic).
    assert!(matches!(
        page.append_into(99, VW::uncommitted(TxnId(3)), b"x"),
        Err(PageError::Malformed("slot index out of range"))
    ));
}

/// cell() refuses an Unused slot too — the one marker arm P01's page does
/// not carry (review round 1, finding 9).
#[test]
fn cell_refuses_an_unused_slot_p04() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let a = page.append_cell(VW::uncommitted(TxnId(1)), b"row").expect("fits");
    buf[SLOTS_BASE + 2 * a as usize..SLOTS_BASE + 2 * a as usize + 2]
        .copy_from_slice(&SLOT_UNUSED.to_le_bytes());
    let view = PageView::parse(&buf).expect("parses");
    assert!(matches!(
        view.cell(a as usize),
        Err(PageError::SlotNotLive { state: SlotState::Unused, .. })
    ));
}

/// The append_into boundary law (review round 1, finding 1): the reused
/// cell must start at or after the slot ARRAY's end, not slot `idx`'s own
/// entry — otherwise a non-final Unused slot on a nearly-full page takes
/// the cell inside the array and the page stops parsing. The hostile
/// state is legal and reachable (it is a post-prune shape, Task 3's
/// output): slot entries 32..58, free_offset 60, live cells at the tail,
/// slot 0 Unused. 26 bytes fit by width arithmetic (60 - 26 = 34) but the
/// true bound is 58 — Full, page untouched.
#[test]
fn append_into_never_writes_inside_the_slot_array() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    for i in 0..13u64 {
        page.append_cell(VW::uncommitted(TxnId(1_000 + i)), &[b'r'; 4][..])
            .expect("fits");
    }
    // Post-prune surgery: slot 0 released (Unused), the cell region's
    // floor moved to one byte past slot 12's entry — the two free bytes
    // a nearly-compacted page carries. Live cells (slots 1..12) sit at
    // the tail, far above free_offset, so the image stays parse-legal.
    let array_end = SLOTS_BASE + 2 * 13;
    buf[SLOTS_BASE..SLOTS_BASE + 2].copy_from_slice(&SLOT_UNUSED.to_le_bytes());
    buf[6..8].copy_from_slice(&((array_end + 2) as u16).to_le_bytes());
    let snapshot = buf;

    let mut page = PageMut::wrap(&mut buf).expect("the post-prune shape parses");
    // A 30-byte cell (26 + 4) "fits" the free_bytes=2 window by no
    // arithmetic — it needs the WIDTH check to refuse... it does not have
    // the width: 26 fixed + 4 payload = 30 > 2 free bytes, so Full fires
    // on width. For the BOUND to be the discriminator the cell must fit
    // by width and fail by bound: shrink free_offset further is
    // impossible (it is already at its floor); instead free the width by
    // using the dead slot 0 cell region: free_offset 60 admits a cell
    // down to 34 with the old buggy bound (34 >= slot 0's entry at 32).
    // A cell of exactly 26 bytes total (empty payload): 60 - 26 = 34.
    // Old bound: 34 >= 32 -> lands INSIDE the array (34 < 58). True
    // bound: 34 < 58 -> Full. Empty payload it is.
    assert!(matches!(
        page.append_into(0, VW::uncommitted(TxnId(99)), b""),
        Err(PageError::Full)
    ));
    assert_eq!(buf, snapshot, "the refusal leaves the image untouched");
    assert!(PageView::parse(&buf).is_ok(), "the page still parses");

    // The same page accepts the reuse the moment free_offset clears the
    // array by a whole cell: move the floor to array_end + 26 and the
    // empty-payload cell lands exactly on the bound.
    let mut buf = snapshot;
    buf[6..8].copy_from_slice(&(array_end as u16).to_le_bytes());
    buf[6..8].copy_from_slice(&((array_end + 26) as u16).to_le_bytes());
    let mut page = PageMut::wrap(&mut buf).expect("parses");
    page.append_into(0, VW::uncommitted(TxnId(99)), b"").expect("fits at the bound");
    let view = page.view().expect("parses after the fit");
    assert_eq!(view.cell(0).expect("cell").payload, b"");

    // Width still refuses first when there is no room at all: a 30-byte
    // cell against 26 free bytes.
    let mut buf = snapshot;
    buf[6..8].copy_from_slice(&((array_end + 26) as u16).to_le_bytes());
    let mut page = PageMut::wrap(&mut buf).expect("parses");
    assert!(matches!(
        page.append_into(0, VW::uncommitted(TxnId(99)), &[b'x'; 4][..]),
        Err(PageError::Full)
    ));
}

// ---- Task 3: PrunePlan + apply_prune (P02/P03/P05/P06/P07) ----

/// The D3 worked example, byte for byte (P02): the HOT chain v1→v2→v3 of
/// row 7 plus the long-dead row 9; the plan `free: [1, 3], redirects:
/// [(0, 2)]`; the after-page's slot words, free_offset, zeroed gap, and
/// the surviving cell's verbatim bytes all pinned.
#[test]
fn the_worked_example_prunes_byte_for_byte_p02() {
    let mut buf = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut buf);
    let v1 = page.append_cell(VW::committed(Hlc(1)), b"v1").expect("fits");
    let v2 = page.append_cell(VW::committed(Hlc(2)), b"v2").expect("fits");
    let v3 = page.append_cell(VW::committed(Hlc(3)), b"v3").expect("fits");
    let r9 = page.append_cell(VW::committed(Hlc(9)), b"r9").expect("fits");
    assert_eq!((v1, v2, v3, r9), (0, 1, 2, 3));
    // The chain words: v1→v2→v3 (heap-only links), v3 the heap-only tip,
    // row 9 a chain-end.
    page.set_next(v1, NextWord::chain(7, v2, NEXT_HEAP_ONLY)).expect("live");
    page.set_next(v2, NextWord::chain(7, v3, NEXT_HEAP_ONLY)).expect("live");
    page.set_next(v3, NextWord::from_raw((NEXT_HEAP_ONLY as u64) << 48))
        .expect("live");
    let (pre, v3_bytes) = {
        // Cells grow DOWN: v3 (slot 2, third append) lives at
        // [PAGE_SIZE-84, PAGE_SIZE-56).
        (buf, buf[PAGE_SIZE - 3 * 28..PAGE_SIZE - 2 * 28].to_vec())
    };

    let plan = PrunePlan {
        free: vec![1, 3],
        redirects: vec![(0, 2)],
        relink: vec![],
    };
    let mut page = PageMut::wrap(&mut buf).expect("rewraps");
    page.apply_prune(&plan).expect("the example plan applies");

    // Slot words: root → Redirect(2); removed → Dead; survivor rewritten
    // to its new offset; slot_count unchanged.
    let view = PageView::parse(&buf).expect("the after-page parses");
    let states: Vec<(u16, SlotState)> = view.slots().collect();
    assert_eq!(states.len(), 4);
    assert_eq!(states[0], (0, SlotState::Redirect(2)));
    assert_eq!(states[1], (1, SlotState::Dead));
    assert_eq!(states[2], (2, SlotState::Live((PAGE_SIZE - 28) as u16)));
    assert_eq!(states[3], (3, SlotState::Dead));
    assert_eq!(view.slot_count(), 4, "slot_count never shrinks");
    // The survivor's cell bytes verbatim at the deepest spot.
    assert_eq!(&buf[PAGE_SIZE - 28..PAGE_SIZE], &v3_bytes[..]);
    // free_offset reset exactly; the gap — old slack and abandoned
    // cells — zeroed.
    let free_offset = u16::from_le_bytes([buf[6], buf[7]]) as usize;
    assert_eq!(free_offset, PAGE_SIZE - 28);
    assert!(buf[SLOTS_BASE + 8..free_offset].iter().all(|&b| b == 0));
    // The pre-page really did differ (the test moved a cell).
    assert_ne!(&pre[PAGE_SIZE - 28..PAGE_SIZE], &buf[PAGE_SIZE - 28..PAGE_SIZE]);
}

/// P03 — validate-then-apply: every malformed plan refuses with the
/// image byte-identical. (The survivors-over-region case is not
/// constructible from a parse-legal image — parse bounds each cell into
/// the region — so the check is replay-side insurance, untested here.)
#[test]
fn malformed_plans_refuse_atomically_p03() {
    // The base page: row A's chain root (0) → v (1), plus a standalone
    // dead tuple (2) and an Unused slot (3, for the double-free case).
    let build = || {
        let mut buf = [0u8; PAGE_SIZE];
        let mut page = PageMut::init(&mut buf);
        let root = page.append_cell(VW::committed(Hlc(1)), b"root").expect("fits");
        let v = page.append_cell(VW::committed(Hlc(2)), b"ver").expect("fits");
        let _dead = page.append_cell(VW::committed(Hlc(3)), b"ded").expect("fits");
        let _spare = page.append_cell(VW::committed(Hlc(4)), b"spa").expect("fits");
        page.set_next(root, NextWord::chain(7, v, NEXT_HEAP_ONLY)).expect("live");
        page.set_next(v, NextWord::from_raw((NEXT_HEAP_ONLY as u64) << 48))
            .expect("live");
        buf[SLOTS_BASE + 2 * 3..SLOTS_BASE + 2 * 3 + 2]
            .copy_from_slice(&SLOT_UNUSED.to_le_bytes());
        buf
    };
    let refuses = |plan: &PrunePlan, why: &str| {
        let mut buf = build();
        let snapshot = buf;
        let mut page = PageMut::wrap(&mut buf).expect("wraps");
        page.apply_prune(plan)
            .expect_err(&format!("plan must refuse: {why}"));
        assert_eq!(buf, snapshot, "{why}: the refusal leaves the image untouched");
        assert!(PageView::parse(&buf).is_ok(), "{why}: the page still parses");
    };
    // From-states.
    {
        let mut buf = build();
        buf[SLOTS_BASE + 2 * 2..SLOTS_BASE + 2 * 2 + 2]
            .copy_from_slice(&SLOT_DEAD.to_le_bytes());
        let mut page = PageMut::wrap(&mut buf).expect("wraps");
        assert!(
            page.apply_prune(&PrunePlan { free: vec![2], redirects: vec![], relink: vec![] })
                .is_err(),
            "free of a Dead slot refuses"
        );
    }
    refuses(
        &PrunePlan { free: vec![3], redirects: vec![], relink: vec![] },
        "free of an Unused slot",
    );
    refuses(
        &PrunePlan { free: vec![], redirects: vec![(0, 9)], relink: vec![] },
        "redirect target out of range",
    );
    refuses(
        &PrunePlan { free: vec![], redirects: vec![(0, 3)], relink: vec![] },
        "redirect target Unused",
    );
    refuses(
        &PrunePlan { free: vec![], redirects: vec![(0, 0)], relink: vec![] },
        "self-redirect",
    );
    refuses(
        &PrunePlan { free: vec![], redirects: vec![], relink: vec![(3, NextWord::NONE)] },
        "relink on a non-live slot",
    );
    refuses(
        &PrunePlan { free: vec![1], redirects: vec![], relink: vec![(1, NextWord::NONE)] },
        "relink on a freed slot",
    );
    refuses(
        &PrunePlan { free: vec![0, 1], redirects: vec![(0, 1)], relink: vec![] },
        "slot carries two verdicts",
    );
    // Closure, pre-transform reading would also refuse this one — but
    // for the WRONG reason (0 is not yet a marker here): 0's redirect
    // would survive pointing at freed 1. Post-transform: same verdict.
    refuses(
        &PrunePlan { free: vec![1], redirects: vec![(0, 1)], relink: vec![] },
        "a surviving redirect points at a freed slot",
    );
    // Closure, the retarget form: a target that is itself redirected.
    refuses(
        &PrunePlan {
            free: vec![],
            redirects: vec![(0, 1), (1, 2)],
            relink: vec![],
        },
        "a redirect target is itself redirected",
    );
    // Closure over an EXISTING image marker whose source the plan leaves
    // untouched (review round Tasks 3-7, finding 1): slot 0 is a marker
    // pointing at slot 1 from an earlier prune; freeing slot 1 alone
    // would leave Redirect -> Dead, a page no parse accepts. Refused.
    {
        let mut buf = build();
        buf[SLOTS_BASE..SLOTS_BASE + 2]
            .copy_from_slice(&(SLOT_REDIRECT | 1u16).to_le_bytes());
        let snapshot = buf;
        {
            let mut page = PageMut::wrap(&mut buf).expect("wraps");
            assert!(
                page.apply_prune(&PrunePlan { free: vec![1], redirects: vec![], relink: vec![] })
                    .is_err(),
                "an existing marker pointing at a freed slot refuses"
            );
        }
        assert_eq!(buf, snapshot, "the refusal leaves the image untouched");
        // And the whole-chain-death form that DOES close: freeing the
        // marker (0) and its target (1) together demotes cleanly.
        let mut page = PageMut::wrap(&mut buf).expect("wraps");
        page.apply_prune(&PrunePlan { free: vec![0, 1], redirects: vec![], relink: vec![] })
            .expect("the closing plan applies");
        let view = PageView::parse(&buf).expect("the page still parses");
        assert!(matches!(view.slot_state(0), Ok(SlotState::Dead)));
    }
    // Range.
    refuses(
        &PrunePlan { free: vec![99], redirects: vec![], relink: vec![] },
        "free slot out of range",
    );
    refuses(
        &PrunePlan { free: vec![], redirects: vec![], relink: vec![(99, NextWord::NONE)] },
        "relink slot out of range",
    );
}

/// P05 — the re-prune retarget: the existing marker Redirect(2) moves to
/// the newer version, the old target's freed slot goes Dead, the new
/// target's cell survives verbatim.
#[test]
fn a_re_prune_retargets_the_marker_p05() {
    // Post-first-prune shape: slot 0 = Redirect(2); slot 2 = live v3
    // (heap-only). The update lands v4 on slot 3; v3's next now points
    // at v4.
    let mut buf = [0u8; PAGE_SIZE];
    {
        let mut page = PageMut::init(&mut buf);
        for payload in [b"a1", b"a2", b"a3"] {
            page.append_cell(VW::committed(Hlc(1)), &payload[..]).expect("fits");
        }
    }
    buf[SLOTS_BASE..SLOTS_BASE + 2].copy_from_slice(&(SLOT_REDIRECT | 2u16).to_le_bytes());
    buf[SLOTS_BASE + 2..SLOTS_BASE + 4].copy_from_slice(&SLOT_DEAD.to_le_bytes());
    {
        let mut page = PageMut::wrap(&mut buf).expect("wraps");
        let v4 = page.append_cell(VW::committed(Hlc(4)), b"v4").expect("fits");
        assert_eq!(v4, 3);
        page.set_next(2, NextWord::chain(7, v4, NEXT_HEAP_ONLY)).expect("live");
    }
    // v4's bytes (the only survivor), captured before the prune.
    let v4_bytes = {
        let view = PageView::parse(&buf).expect("parses");
        match view.slot_state(3).expect("state") {
            SlotState::Live(off) => buf[off as usize..off as usize + 28].to_vec(),
            other => panic!("slot 3 live, got {other:?}"),
        }
    };
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    let plan = PrunePlan {
        free: vec![2],
        redirects: vec![(0, 3)],
        relink: vec![],
    };
    page.apply_prune(&plan).expect("retarget applies");
    let view = PageView::parse(&buf).expect("parses");
    let states: Vec<(u16, SlotState)> = view.slots().collect();
    assert_eq!(states[0], (0, SlotState::Redirect(3)), "the marker retargets");
    assert_eq!(states[3], (3, SlotState::Live((PAGE_SIZE - 28) as u16)));
    // Slot 2's cell is REMOVED (the middle version freed); slot 3 (v4)
    // is the only survivor and lands deepest-first at the tail.
    assert_eq!(states[2], (2, SlotState::Dead), "the old target goes Dead");
    assert_eq!(&buf[PAGE_SIZE - 28..PAGE_SIZE], &v4_bytes[..], "v4 verbatim");
    let free_offset = u16::from_le_bytes([buf[6], buf[7]]) as usize;
    assert_eq!(free_offset, PAGE_SIZE - 28);
}

/// P06 — the no-verdict prune is a no-op on a packed page: survivors
/// re-pack in slot order reproduce the append layout byte for byte
/// (marker-free pages parse identically, and the transform adds no
/// churn).
#[test]
fn an_empty_plan_reproduces_a_packed_page_byte_for_byte_p06() {
    let mut buf = [0u8; PAGE_SIZE];
    {
        let mut page = PageMut::init(&mut buf);
        for i in 0..5u64 {
            page.append_cell(VW::committed(Hlc(i)), &[b'x'; 9][..]).expect("fits");
        }
    }
    let snapshot = buf;
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    page.apply_prune(&PrunePlan { free: vec![], redirects: vec![], relink: vec![] })
        .expect("the empty plan applies");
    assert_eq!(buf, snapshot, "a packed page survives an empty prune unchanged");
}

/// P07 — the whole-chain-death prune (review-round-PG F1): a page
/// carrying Redirect(2) from an earlier prune whose last version has
/// since died; the plan `free: [0, 2]` demotes the marker and frees the
/// last version in ONE pass — the post-transform closure passes because
/// no redirect survives.
#[test]
fn the_whole_chain_death_prune_demotes_and_frees_in_one_pass_p07() {
    let mut buf = [0u8; PAGE_SIZE];
    {
        let mut page = PageMut::init(&mut buf);
        for payload in [b"c1", b"c2", b"c3"] {
            page.append_cell(VW::committed(Hlc(1)), &payload[..]).expect("fits");
        }
        // The earlier prune's output: root Redirect(2), middle Dead, tip
        // (slot 2) the chain's last version — heap-only.
        buf[SLOTS_BASE..SLOTS_BASE + 2]
            .copy_from_slice(&(SLOT_REDIRECT | 2u16).to_le_bytes());
        buf[SLOTS_BASE + 2..SLOTS_BASE + 4].copy_from_slice(&SLOT_DEAD.to_le_bytes());
    }
    // The tip has since died (the delete stamped before the earlier
    // prune is beside the point here — the plan names it).
    let mut page = PageMut::wrap(&mut buf).expect("wraps");
    let plan = PrunePlan { free: vec![0, 2], redirects: vec![], relink: vec![] };
    page.apply_prune(&plan).expect("the whole-chain-death plan applies");
    let view = PageView::parse(&buf).expect("parses");
    let states: Vec<(u16, SlotState)> = view.slots().collect();
    assert_eq!(states[0], (0, SlotState::Dead), "the marker demotes");
    assert_eq!(states[2], (2, SlotState::Dead), "the last version frees");
    let free_offset = u16::from_le_bytes([buf[6], buf[7]]) as usize;
    assert_eq!(free_offset, PAGE_SIZE, "no survivors: the region resets");
    assert!(buf[SLOTS_BASE + 6..PAGE_SIZE].iter().all(|&b| b == 0));
}

/// The redo primitives over raw images (D4): insert-v2's three placement
/// laws (fresh page init, reuse, beyond-slot_count refusal), the deleter
/// stamp's clear-then-OR, relink's marker refusal, prune/slot-free
/// delegation.
#[test]
fn redo_primitives_apply_over_raw_images() {
    // Insert on a never-written page initializes it (D8).
    let mut img = [0u8; PAGE_SIZE];
    let cell = encode_cell(VW::uncommitted(TxnId(1)), b"row").expect("fits");
    cascade_page::redo::apply_heap_insert_v2(&mut img, 0, &cell).expect("applies");
    let view = PageView::parse(&img).expect("parses");
    assert_eq!(view.slot_count(), 1);

    // Reuse path and the offset law.
    let c2 = encode_cell(VW::uncommitted(TxnId(2)), b"two").expect("fits");
    cascade_page::redo::apply_heap_insert_v2(&mut img, 1, &c2).expect("fresh append");
    assert!(matches!(
        cascade_page::redo::apply_heap_insert_v2(&mut img, 5, &c2),
        Err(PageError::Malformed("insert names a slot beyond slot_count (any fullness)"))
    ));
    img[SLOTS_BASE..SLOTS_BASE + 2].copy_from_slice(&SLOT_UNUSED.to_le_bytes());
    let c3 = encode_cell(VW::uncommitted(TxnId(3)), b"tri").expect("fits");
    cascade_page::redo::apply_heap_insert_v2(&mut img, 0, &c3).expect("reuse");
    assert!(matches!(
        cascade_page::redo::apply_heap_insert_v2(&mut img, 1, &c3),
        Err(PageError::SlotNotFree { slot: 1, state: SlotState::Live(_) })
    ));
    // A corrupt cell refuses before anything is written.
    let snapshot = img;
    assert!(cascade_page::redo::apply_heap_insert_v2(&mut img, 2, b"junk").is_err());
    assert_eq!(img, snapshot);

    // The deleter stamp: lock bits clear-then-OR; clear_next ends the
    // chain and drops HEAP_ONLY.
    let mut img = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut img);
    page.append_cell(VW::uncommitted(TxnId(1)), b"row").expect("fits");
    page.set_next(0, NextWord::chain(7, 2, NEXT_HEAP_ONLY | NEXT_HAS_TOAST))
        .expect("live");
    cascade_page::redo::apply_stamp_deleter(
        &mut img,
        0,
        VW::committed(Hlc(5)),
        NEXT_XMAX_LOCK_ONLY,
        false,
    )
    .expect("stamps");
    let view = PageView::parse(&img).expect("parses");
    let c = view.cell(0).expect("cell");
    assert_eq!(c.xmax, VW::committed(Hlc(5)));
    // Position and the non-lock flags survive; the lock bit is set.
    assert_eq!(c.next.page_no(), 7);
    assert_eq!(c.next.slot(), 2);
    assert!(c.next.flags() & NEXT_XMAX_LOCK_ONLY != 0);
    assert!(c.next.flags() & NEXT_HAS_NEXT != 0);
    assert!(c.next.flags() & NEXT_HAS_TOAST != 0);
    assert!(c.next.flags() & NEXT_HEAP_ONLY != 0);
    // Flags outside the lock mask refuse, before any write.
    assert!(matches!(
        cascade_page::redo::apply_stamp_deleter(&mut img, 0, VW::committed(Hlc(6)), NEXT_HEAP_ONLY, false),
        Err(PageError::Malformed("deleter stamp's flags carry bits outside the lock-flag mask"))
    ));
    // clear_next zeroes the pointer and HEAP_ONLY + HAS_NEXT, keeps the
    // lock bit and TOAST.
    cascade_page::redo::apply_stamp_deleter(&mut img, 0, VW::committed(Hlc(6)), 0, true)
        .expect("stamps");
    let view = PageView::parse(&img).expect("parses");
    let c = view.cell(0).expect("cell");
    assert!(!c.next.has_next());
    // clear-then-OR with next_flags = 0 also CLEARS the lock bit the
    // first stamp set — the record's bits are the whole lock state.
    assert_eq!(c.next, NextWord::from_raw((NEXT_HAS_TOAST as u64) << 48));

    // Relink and slot-free delegate with their refusals.
    cascade_page::redo::apply_relink(
        &mut img,
        0,
        NextWord::chain(7, 3, NEXT_HEAP_ONLY),
    )
    .expect("relinks");
    assert!(cascade_page::redo::apply_relink(&mut img, 9, NextWord::NONE).is_err());
    // Slot-free: Dead → Unused; Live and Unused refuse.
    let mut img = [0u8; PAGE_SIZE];
    let mut page = PageMut::init(&mut img);
    page.append_cell(VW::committed(Hlc(1)), b"r").expect("fits");
    img[SLOTS_BASE..SLOTS_BASE + 2].copy_from_slice(&SLOT_DEAD.to_le_bytes());
    cascade_page::redo::apply_slot_free(&mut img, 0).expect("frees");
    let view = PageView::parse(&img).expect("parses");
    assert!(matches!(view.slot_state(0), Ok(SlotState::Unused)));
    assert!(
        matches!(
            cascade_page::redo::apply_slot_free(&mut img, 0),
            Err(PageError::SlotNotFree { state: SlotState::Unused, .. })
        ),
        "double free refuses"
    );
}
