//! The debug slice's shared data pieces: the worker-shared [`Table`], the
//! per-connection [`Wal`] wiring, and the debug row-image format
//! ([`debug_row_image`] / [`parse_heap_insert_row`]) that recovery, the
//! session engine ([`crate::debug_engine`]), and the bench parity suite
//! all share.
//!
//! Step 2b of the wire migration moved the WIRE half (framing, the simple
//! query loop, reaper wrappers) to `cascade-session`, and the STATEMENT
//! half to [`crate::debug_engine`] — this module keeps only what those,
//! recovery, and the bench binary read directly.

use std::{cell::RefCell, sync::Arc};

use cascade_wal::WalWriter;

/// The debug table's row image as it rides in a heap cell's payload:
/// `[id i32][val_len u16][val bytes]`, LE (the segment lives in the
/// HEAP_INSERT record, so the payload is just the row). Public because the
/// format is a contract, not a secret: [`crate::recovery`]'s replay and test
/// fixtures stage the same bytes the engine writes. The u16 value length
/// is safe because [`cascade_page::encode_cell`] — which this payload
/// always goes through — refuses a cell past `u16::MAX` before any bytes
/// land.
pub fn debug_row_image(id: i32, val: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(6 + val.len());
    p.extend_from_slice(&id.to_le_bytes());
    p.extend_from_slice(&(val.len() as u16).to_le_bytes());
    p.extend_from_slice(val.as_bytes());
    p
}

/// The replay side of [`debug_row_image`]. `None` on a payload that
/// disagrees with the shape — a CRC-valid record carrying one is a buggy
/// encoder, and the caller refuses it as corruption.
pub fn parse_debug_row(payload: &[u8]) -> Option<(i32, String)> {
    if payload.len() < 6 {
        return None;
    }
    let id = i32::from_le_bytes(payload[..4].try_into().expect("4 bytes"));
    let val_len = u16::from_le_bytes(payload[4..6].try_into().expect("2 bytes")) as usize;
    if payload.len() != 6 + val_len {
        return None;
    }
    // Strict UTF-8: a shape-valid image with undecodable bytes is not a
    // row — `None` refuses it (recovery maps None to Corrupt) instead of
    // coercing to U+FFFD and serving a row nobody can vouch for.
    String::from_utf8(payload[6..].to_vec()).ok().map(|val| (id, val))
}

/// The HEAP_INSERT record's cell, decoded to the debug row it carries —
/// the one decode path for the row image (parse_cell + [`parse_debug_row`]
/// composed). `None` on any shape disagreement; recovery maps `None` to a
/// named `Corrupt` refusal, tests and the parity suite unwrap.
pub fn parse_heap_insert_row(cell: &[u8]) -> Option<(i32, String)> {
    cascade_page::parse_cell(cell)
        .ok()
        .and_then(|c| parse_debug_row(c.payload))
}

/// Per-connection WAL wiring (T1.11, FR-27; M6 storage §9): the DB's
/// shared writer, whose durability is the local log store (the sink).
/// `Arc`-shared across workers — there is no per-reactor file handle
/// anymore: flushes go through `flush_wal_sink`, and the log store owns
/// the device I/O on whichever core a flush runs on.
pub struct Wal {
    pub writer: Arc<WalWriter>,
}

/// The worker-shared debug table: `debug_table(id INT, val TEXT)`, one
/// instance per worker reactor. Sessions on the same worker see each
/// other's committed rows; cross-worker visibility is out of slice scope
/// (the catalog, not the session, owns placement in later milestones).
#[derive(Default)]
pub struct Table {
    rows: RefCell<Vec<Row>>,
}

/// One debug row: `(id INT, val TEXT)`.
pub type Row = (i32, String);

impl Table {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds replayed rows (T3.3 recovery): the table's initial contents,
    /// applied before any session runs on this reactor. Rows arrive in
    /// commit order — the order the previous boot acked them in.
    pub fn seed(&self, rows: &[(i32, String)]) {
        self.rows.borrow_mut().extend_from_slice(rows);
    }

    pub(crate) fn insert(&self, row: Row) {
        self.rows.borrow_mut().push(row);
    }

    /// Snapshot: values are copied out so no borrow is held across an
    /// await (another session on this reactor may run during the flush).
    pub(crate) fn snapshot(&self) -> Vec<Row> {
        self.rows.borrow().clone()
    }
}
