//! Key helpers (access-api design §5.9, C13/C23): built on the
//! `cascade-pgtypes` encoders under the A7 exception. These are the on-disk
//! key format from the moment an engine lands — extend, never re-encode.

use crate::ids::ColId;
use crate::locator::RowLocator;
use crate::row::{Datum, Row};
use cascade_pgtypes::{
    concat, encode_bool, encode_int8, encode_null, encode_text, is_null, KeyBytes, NulInText,
};

/// The key of `cols` in `row`, with nulls encoded (null sorts last). For
/// index entry keys and primary keys. Err if a text value has an interior
/// NUL (the encoder's refusal; PostgreSQL's text input already refuses NUL,
/// so this is defensive — C23).
pub fn encode_key(row: &Row, cols: &[ColId]) -> Result<KeyBytes, NulInText> {
    let mut parts = Vec::with_capacity(cols.len());
    for c in cols {
        parts.push(encode_datum(&row.0[c.0 as usize])?);
    }
    Ok(concat(&parts))
}

/// The same, but `None` if any column is null: the unique check skips such
/// keys, because nulls are distinct (layer §11.4).
pub fn unique_probe_key(row: &Row, cols: &[ColId]) -> Result<Option<KeyBytes>, NulInText> {
    let mut parts = Vec::with_capacity(cols.len());
    for c in cols {
        let d = &row.0[c.0 as usize];
        if matches!(d, Datum::Null) {
            return Ok(None);
        }
        parts.push(encode_datum(d)?);
    }
    Ok(Some(concat(&parts)))
}

/// A non-unique index's tree key: the column key followed by the locator
/// (layer §11.4, btree B8).
pub fn nonunique_entry_key(key: &KeyBytes, loc: &RowLocator) -> KeyBytes {
    let mut b = key.0.clone();
    b.extend_from_slice(&loc_bytes(loc));
    KeyBytes(b)
}

fn encode_datum(d: &Datum) -> Result<KeyBytes, NulInText> {
    match d {
        Datum::Null => Ok(encode_null()),
        Datum::Int32(v) => Ok(encode_int8(i64::from(*v))),
        Datum::Int64(v) => Ok(encode_int8(*v)),
        Datum::Text(s) => encode_text(s),
        Datum::Bool(b) => Ok(encode_bool(*b)),
    }
}

fn loc_bytes(loc: &RowLocator) -> Vec<u8> {
    match loc {
        RowLocator::Pk(k) => [[0x00].as_slice(), k.0.as_slice()].concat(),
        RowLocator::Tid(t) => [
            [0x01].as_slice(),
            &t.page.segment.0.to_be_bytes(),
            &t.page.page_no.to_be_bytes(),
            &t.slot.to_be_bytes(),
        ]
        .concat(),
    }
}

#[allow(unused)]
fn _null_marker_check(k: &KeyBytes) -> bool {
    is_null(k)
}
