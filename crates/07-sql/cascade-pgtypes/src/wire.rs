//! The wire-format module (sql-mvp-design §6, D7): one encoding authority
//! for the MVP's four types — PostgreSQL-exact text parsing, text/binary
//! wire encodings, and the value ordering.
//!
//! **Every parse rule below is verified against a live PostgreSQL 16.16
//! instance (2026-12-16, throwaway cluster)** — the golden vectors in the
//! tests are the server's own answers, not recollection. Where this module's
//! earlier design sketch guessed wrong (int/bool input DOES skip leading and
//! trailing whitespace — PG 10+ `pg_strtointNN`/`parse_bool_with_len`
//! normalize it), the server's behavior won.

use std::cmp::Ordering;

use crate::oid;
use crate::TypeOid;

/// A self-contained SQL value: the executor's evaluation result and the
/// wire codec's currency. `cascade-access-api`'s `Datum` maps to this with
/// a total 4-arm match at the executor boundary (D7 — keeps the A7
/// exception's shape: pgtypes stays below access-api).
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    /// SQL NULL.
    Null,
    /// `int4` (wire OID 23).
    Int32(i32),
    /// `int8` (wire OID 20).
    Int64(i64),
    /// `text` (wire OID 25); interior NULs are refused everywhere.
    Text(String),
    /// `bool` (wire OID 16).
    Bool(bool),
}

/// A parse/encode failure, carrying the SQLSTATE's error class through its
/// variant (the executor maps to the wire's ErrorResponse fields; D4).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ValueError {
    /// `22P02` — text input with invalid syntax for the type.
    #[error("invalid input syntax (oid {oid:?}): {input:?}")]
    InvalidText {
        /// The target type's OID.
        oid: TypeOid,
        /// The offending input.
        input: String,
    },
    /// `22003` — a numeric literal beyond the target type's range.
    #[error("value {input:?} is out of range (oid {oid:?})")]
    NumericOutOfRange {
        /// The target type's OID.
        oid: TypeOid,
        /// The offending input.
        input: String,
    },
    /// `22P03` — binary input with the wrong length (or an unknown OID).
    #[error("incorrect binary data format (oid {oid:?}, len {len})")]
    InvalidBinary {
        /// The target type's OID.
        oid: TypeOid,
        /// The byte length that arrived.
        len: usize,
    },
    /// `22021` — a NUL byte in text (PostgreSQL refuses 0x00 in text
    /// values; it would also break the key encoding's prefix-freeness).
    #[error("invalid byte sequence: NUL in text")]
    NulInText,
    /// `22021` — binary text whose bytes are not valid server-encoding
    /// (UTF-8) — PG's `textrecv` answers "invalid byte sequence for
    /// encoding UTF8: 0xNN" (character_not_in_repertoire), the same class
    /// as NUL, never invalid_input_syntax.
    #[error("invalid byte sequence for encoding UTF8")]
    InvalidEncoding,
}

/// Text input → value, PostgreSQL's input-function rules (golden-verified
/// against PG 16.16):
///
/// - **int4/int8**: leading and trailing whitespace skipped, an optional
///   single sign, at least one ASCII digit (leading zeros fine), nothing
///   else. Overflow → `NumericOutOfRange`; garbage → `InvalidText`.
/// - **bool**: whitespace skipped, then a case-insensitive match against
///   PG's `boolin` tables (`true/t/yes/y/on/1`, `false/f/no/n/off/0`).
/// - **text**: any string that contains no NUL byte.
pub fn parse_text(oid: TypeOid, s: &str) -> Result<SqlValue, ValueError> {
    match oid.0 {
        x if x == oid::INT4.0 => parse_signed(s, 4).map(|v| SqlValue::Int32(v as i32)),
        x if x == oid::INT8.0 => parse_signed(s, 8).map(SqlValue::Int64),
        x if x == oid::BOOL.0 => parse_bool_text(s).map(SqlValue::Bool),
        x if x == oid::TEXT.0 => {
            if s.as_bytes().contains(&0) {
                Err(ValueError::NulInText)
            } else {
                Ok(SqlValue::Text(s.to_string()))
            }
        }
        _ => Err(ValueError::InvalidText { oid, input: s.to_string() }),
    }
}

/// The shared int4/int8 text parser: whitespace-skip, sign, digits, range.
fn parse_signed(s: &str, width: u8) -> Result<i64, ValueError> {
    let oid = if width == 4 { oid::INT4 } else { oid::INT8 };
    let out_of_range = |input: &str| {
        Err(ValueError::NumericOutOfRange { oid, input: input.to_string() })
    };
    let invalid = |input: &str| {
        Err(ValueError::InvalidText { oid, input: input.to_string() })
    };

    // PG skips isspace() on both ends (space, \t, \n, \v, \f, \r).
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    let mut chars = t.chars().peekable();
    let mut negative = false;
    if let Some(&first) = chars.peek() {
        if first == '+' || first == '-' {
            negative = first == '-';
            chars.next();
        }
    }
    let mut acc: i128 = 0;
    let mut digits = 0usize;
    for ch in chars {
        let d = match ch.to_digit(10) {
            Some(d) => d as i128,
            None => return invalid(s),
        };
        acc = acc * 10 + d;
        digits += 1;
        // Early bound check: an i128 accumulator cannot overflow here for
        // any realistic input (int8's 19 digits fit easily).
        if width == 4 && acc > i32::MAX as i128 + 1 {
            return out_of_range(s);
        }
        if width == 8 && acc > i64::MAX as i128 + 1 {
            return out_of_range(s);
        }
    }
    if digits == 0 {
        return invalid(s);
    }
    let v = if negative { -acc } else { acc };
    if width == 4 {
        if v > i32::MAX as i128 || v < i32::MIN as i128 {
            return out_of_range(s);
        }
        Ok(v as i64)
    } else if v > i64::MAX as i128 || v < i64::MIN as i128 {
        out_of_range(s)
    } else {
        Ok(v as i64)
    }
}

/// PG's `boolin`/`pg_parsebool` law (bool.c, datatype-boolean.html): the
/// full forms `true/yes/on/1` vs `false/no/off/0`, case-insensitive,
/// whitespace skipped on both ends — and any UNIQUE PREFIX of those forms
/// is accepted (`tru`, `tr`, `ye`, `fals`, `of` all parse; a prefix
/// ambiguous across the two sides, like `o` (on/off), is 22P02).
fn parse_bool_text(s: &str) -> Result<bool, ValueError> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    const TRUE_STR: [&str; 4] = ["true", "yes", "on", "1"];
    const FALSE_STR: [&str; 4] = ["false", "no", "off", "0"];
    let lower = t.to_ascii_lowercase();
    let n = lower.len();
    if n == 0 {
        return Err(ValueError::InvalidText { oid: oid::BOOL, input: s.to_string() });
    }
    // The single-character forms are their own unique prefixes; anything
    // longer matches every form it prefixes — accepted only when exactly
    // ONE side claims it.
    let true_side = lower == "t" || TRUE_STR.iter().any(|f| f.starts_with(&lower));
    let false_side = lower == "f" || FALSE_STR.iter().any(|f| f.starts_with(&lower));
    match (true_side, false_side) {
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        // Ambiguous ("o" prefixes both "on" and "off") or no match.
        _ => Err(ValueError::InvalidText { oid: oid::BOOL, input: s.to_string() }),
    }
}

/// The wire TEXT format for a result column (PostgreSQL text output):
/// integers as decimal strings, bool as `t`/`f`, text as its UTF-8 bytes.
/// NULL never reaches here — a row cell carries `None` instead.
pub fn encode_text_wire(v: &SqlValue) -> Vec<u8> {
    match v {
        SqlValue::Null => {
            debug_assert!(false, "NULL is a None row cell, never an encoded value");
            Vec::new()
        }
        SqlValue::Int32(i) => i.to_string().into_bytes(),
        SqlValue::Int64(i) => i.to_string().into_bytes(),
        SqlValue::Text(s) => s.as_bytes().to_vec(),
        SqlValue::Bool(b) => vec![if *b { b't' } else { b'f' }],
    }
}

/// The wire BINARY payload for a value: int4 = 4 bytes BE, int8 = 8 BE,
/// bool = 1 byte (0/1), text = raw UTF-8 (NUL refused — PostgreSQL text
/// cannot carry 0x00 in any format). The caller frames the 4-byte length.
/// The value's variant must match the column's OID.
pub fn encode_binary_wire(v: &SqlValue, oid: TypeOid) -> Result<Vec<u8>, ValueError> {
    let wrong = || ValueError::InvalidBinary { oid, len: 0 };
    match (v, oid.0) {
        (SqlValue::Int32(i), o) if o == oid::INT4.0 => Ok(i.to_be_bytes().to_vec()),
        (SqlValue::Int64(i), o) if o == oid::INT8.0 => Ok(i.to_be_bytes().to_vec()),
        (SqlValue::Bool(b), o) if o == oid::BOOL.0 => Ok(vec![u8::from(*b)]),
        (SqlValue::Text(s), o) if o == oid::TEXT.0 => {
            if s.as_bytes().contains(&0) {
                Err(ValueError::NulInText)
            } else {
                Ok(s.as_bytes().to_vec())
            }
        }
        (SqlValue::Null, _) | (_, _) => Err(wrong()),
    }
}

/// Binary input → value (PG's recv functions): exact lengths for the fixed
/// types, bool per `boolrecv` (any nonzero byte = true), text as UTF-8.
pub fn decode_binary_wire(oid: TypeOid, bytes: &[u8]) -> Result<SqlValue, ValueError> {
    let wrong_len = |len: usize| Err(ValueError::InvalidBinary { oid, len });
    match oid.0 {
        x if x == oid::INT4.0 => {
            if bytes.len() != 4 {
                return wrong_len(bytes.len());
            }
            Ok(SqlValue::Int32(i32::from_be_bytes(
                bytes[..4].try_into().expect("len 4 checked"),
            )))
        }
        x if x == oid::INT8.0 => {
            if bytes.len() != 8 {
                return wrong_len(bytes.len());
            }
            Ok(SqlValue::Int64(i64::from_be_bytes(
                bytes[..8].try_into().expect("len 8 checked"),
            )))
        }
        x if x == oid::BOOL.0 => {
            if bytes.len() != 1 {
                return wrong_len(bytes.len());
            }
            // PG's boolrecv: any nonzero byte is true.
            Ok(SqlValue::Bool(bytes[0] != 0))
        }
        x if x == oid::TEXT.0 => {
            let s = String::from_utf8(bytes.to_vec()).map_err(|_| {
                // PG's textrecv verifies the server encoding: invalid bytes
                // are 22021 character_not_in_repertoire, NOT 22P02.
                ValueError::InvalidEncoding
            })?;
            if s.as_bytes().contains(&0) {
                return Err(ValueError::NulInText);
            }
            Ok(SqlValue::Text(s))
        }
        _ => wrong_len(bytes.len()),
    }
}

/// Total value ordering within one resolved type: int4/int8 promote to i64,
/// text compares bytewise (C collation, D-9g), bool `false < true`. Returns
/// `None` when either side is NULL (the caller applies PG's NULL rules —
/// comparisons with NULL yield NULL, sorts place NULLs per direction).
/// A cross-type mismatch that the analyzer already refused is a debug event;
/// release returns `None` (the caller treats it as an unordered pair).
pub fn compare(a: &SqlValue, b: &SqlValue) -> Option<Ordering> {
    match (a, b) {
        (SqlValue::Null, _) | (_, SqlValue::Null) => None,
        (SqlValue::Int32(x), SqlValue::Int32(y)) => Some(x.cmp(y)),
        (SqlValue::Int32(x), SqlValue::Int64(y)) => {
            Some(i64::from(*x).cmp(y))
        }
        (SqlValue::Int64(x), SqlValue::Int32(y)) => {
            Some(x.cmp(&i64::from(*y)))
        }
        (SqlValue::Int64(x), SqlValue::Int64(y)) => Some(x.cmp(y)),
        (SqlValue::Text(x), SqlValue::Text(y)) => Some(x.as_bytes().cmp(y.as_bytes())),
        (SqlValue::Bool(x), SqlValue::Bool(y)) => Some(x.cmp(y)),
        _ => {
            debug_assert!(false, "compare on mismatched types: {a:?} vs {b:?}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid;

    fn t4(s: &str) -> Result<i32, ValueError> {
        match parse_text(oid::INT4, s)? {
            SqlValue::Int32(v) => Ok(v),
            other => panic!("expected Int32, got {other:?}"),
        }
    }

    // ---- WT-1: int text parse (golden vectors from live PG 16.16) ----

    #[test]
    fn wt1_int4_accepts_sign_leading_zeros_and_whitespace() {
        assert_eq!(t4("42"), Ok(42));
        assert_eq!(t4(" 42"), Ok(42));
        assert_eq!(t4("42 "), Ok(42));
        assert_eq!(t4(" 42 "), Ok(42));
        assert_eq!(t4("+42"), Ok(42));
        assert_eq!(t4("-7"), Ok(-7));
        assert_eq!(t4("007"), Ok(7));
        assert_eq!(t4("2147483647"), Ok(i32::MAX));
        assert_eq!(t4("-2147483648"), Ok(i32::MIN));
    }

    // The whitespace-class DISCRIMINATOR: PG's int input skips exactly
    // space, \t, \n, \f, \r (scanner_isspace) and refuses \v (0x0B) —
    // verified against the live cluster. Rust's is_ascii_whitespace is the
    // same 5-char set, so this test fails loudly if anyone widens it to full
    // isspace.
    #[test]
    fn wt1b_whitespace_class_matches_pg_exactly() {
        assert_eq!(t4("\n42"), Ok(42));
        assert_eq!(t4("\u{000C}42"), Ok(42));
        assert_eq!(t4("\r42"), Ok(42));
        assert!(matches!(t4("\u{000B}42"), Err(ValueError::InvalidText { .. })));
    }

    #[test]
    fn wt1_int4_rejects_empty_garbage_and_overflow() {
        for bad in ["", "4x", "x4", "--4", "4.0"] {
            assert!(
                matches!(t4(bad), Err(ValueError::InvalidText { .. })),
                "int4 {bad:?} must be InvalidText"
            );
        }
        assert!(matches!(
            t4("2147483648"),
            Err(ValueError::NumericOutOfRange { .. })
        ));
        assert!(matches!(
            t4("-2147483649"),
            Err(ValueError::NumericOutOfRange { .. })
        ));
    }

    #[test]
    fn wt1_int8_rules_mirror_int4_at_its_bounds() {
        let v = |s: &str| -> Result<i64, ValueError> {
            match parse_text(oid::INT8, s) {
                Ok(SqlValue::Int64(v)) => Ok(v),
                other => panic!("expected Int64, got {other:?}"),
            }
        };
        assert_eq!(v(" 9223372036854775807 "), Ok(i64::MAX));
        assert_eq!(v("-9223372036854775808"), Ok(i64::MIN));
        assert_eq!(v("42 "), Ok(42));
        // Error cases call parse_text directly — the `v` helper panics on
        // non-Int64 results by design.
        assert!(matches!(
            parse_text(oid::INT8, "9223372036854775808"),
            Err(ValueError::NumericOutOfRange { .. })
        ));
        assert!(matches!(
            parse_text(oid::INT8, ""),
            Err(ValueError::InvalidText { .. })
        ));
    }

    // ---- WT-2: bool text forms ----

    #[test]
    fn wt2_bool_accepts_all_twelve_forms_case_insensitive_with_whitespace() {
        for s in ["true", "t", "yes", "y", "on", "1", "TRUE", "T", " 1 "] {
            assert_eq!(
                parse_text(oid::BOOL, s),
                Ok(SqlValue::Bool(true)),
                "bool {s:?} (true-side)"
            );
        }
        for s in ["false", "f", "no", "n", "off", "0", "False", "F", " 0 "] {
            assert_eq!(
                parse_text(oid::BOOL, s),
                Ok(SqlValue::Bool(false)),
                "bool {s:?} (false-side)"
            );
        }
        for bad in ["maybe", "2", "", "truee"] {
            assert!(matches!(
                parse_text(oid::BOOL, bad),
                Err(ValueError::InvalidText { .. })
            ));
        }
    }

    // PG's parsebool accepts UNIQUE PREFIXES of the accepted forms
    // (datatype-boolean.html: "Unique prefixes of these strings are also
    // accepted"); a prefix ambiguous across the two sides is 22P02.
    // Vectors probed against live PG 16.16.
    #[test]
    fn wt2b_bool_unique_prefixes_parse_ambiguity_errors() {
        for s in ["tru", "tr", "ye", "y", "t", "oN"] {
            assert_eq!(
                parse_text(oid::BOOL, s),
                Ok(SqlValue::Bool(true)),
                "bool prefix {s:?} (true-side)"
            );
        }
        for s in ["fals", "fa", "of", "n", "no"] {
            assert_eq!(
                parse_text(oid::BOOL, s),
                Ok(SqlValue::Bool(false)),
                "bool prefix {s:?} (false-side)"
            );
        }
        for bad in ["o", "onn", "yea", "truex"] {
            assert!(
                matches!(parse_text(oid::BOOL, bad), Err(ValueError::InvalidText { .. })),
                "bool {bad:?} must be InvalidText"
            );
        }
    }

    // Invalid UTF-8 in binary text is 22021 (character_not_in_repertoire,
    // PG's textrecv server-encoding check), NOT 22P02 invalid-input-syntax.
    #[test]
    fn wt7_binary_text_invalid_utf8_is_22021() {
        assert_eq!(
            decode_binary_wire(oid::TEXT, &[0xC3, 0x28]),
            Err(ValueError::InvalidEncoding)
        );
        // A NUL still answers the NulInText variant (same 22021 class).
        assert_eq!(
            decode_binary_wire(oid::TEXT, b"a\0b"),
            Err(ValueError::NulInText)
        );
        // Valid UTF-8 decodes normally.
        assert_eq!(
            decode_binary_wire(oid::TEXT, "héllo".as_bytes()),
            Ok(SqlValue::Text("héllo".into()))
        );
    }

    // ---- WT-3/WT-7: text wire encodings ----

    #[test]
    fn wt3_text_wire_renders_pg_shapes() {
        assert_eq!(encode_text_wire(&SqlValue::Int32(42)), b"42");
        assert_eq!(encode_text_wire(&SqlValue::Int64(-1)), b"-1");
        assert_eq!(encode_text_wire(&SqlValue::Bool(true)), b"t");
        assert_eq!(encode_text_wire(&SqlValue::Bool(false)), b"f");
        assert_eq!(encode_text_wire(&SqlValue::Text("héllo".into())), "héllo".as_bytes());
    }

    // ---- WT-4: binary vectors, byte-exact ----

    #[test]
    fn wt4_binary_encodes_pg_exact() {
        assert_eq!(
            encode_binary_wire(&SqlValue::Int32(42), oid::INT4).expect("enc"),
            vec![0, 0, 0, 42]
        );
        assert_eq!(
            encode_binary_wire(&SqlValue::Int64(-1), oid::INT8).expect("enc"),
            vec![255; 8]
        );
        assert_eq!(
            encode_binary_wire(&SqlValue::Bool(true), oid::BOOL).expect("enc"),
            vec![1]
        );
        assert_eq!(
            encode_binary_wire(&SqlValue::Text("héllo".into()), oid::TEXT).expect("enc"),
            "héllo".as_bytes()
        );
    }

    // ---- WT-5: binary decode ----

    #[test]
    fn wt5_binary_decode_validates() {
        assert_eq!(
            decode_binary_wire(oid::INT4, &[0, 0, 0, 42]),
            Ok(SqlValue::Int32(42))
        );
        assert!(matches!(
            decode_binary_wire(oid::INT4, &[0, 0]),
            Err(ValueError::InvalidBinary { .. })
        ));
        // PG's boolrecv: any nonzero byte is true.
        assert_eq!(
            decode_binary_wire(oid::BOOL, &[1]),
            Ok(SqlValue::Bool(true))
        );
        assert_eq!(
            decode_binary_wire(oid::BOOL, &[0]),
            Ok(SqlValue::Bool(false))
        );
        assert!(matches!(
            decode_binary_wire(oid::BOOL, &[0, 0]),
            Err(ValueError::InvalidBinary { .. })
        ));
    }

    // ---- Round-2 fidelity: PG refuses non-ASCII whitespace and non-ASCII
    // digits in int input (verified live) — Rust's is_ascii_whitespace and
    // to_digit(10) share those refusals by construction. Pinned here.

    #[test]
    fn wt2b_non_ascii_whitespace_and_digits_refused() {
        // NBSP (U+00A0) leading.
        assert!(matches!(
            parse_text(oid::INT4, "\u{00A0}42"),
            Err(ValueError::InvalidText { .. })
        ));
        // Arabic-Indic digits.
        assert!(matches!(
            parse_text(oid::INT4, "\u{0664}\u{0662}"),
            Err(ValueError::InvalidText { .. })
        ));
    }

    // ---- WT-6: value ordering ----

    #[test]
    fn wt6_compare_orders_and_propagates_null() {
        assert_eq!(
            compare(&SqlValue::Int32(1), &SqlValue::Int64(2)),
            Some(Ordering::Less)
        );
        assert_eq!(compare(&SqlValue::Int64(2), &SqlValue::Int32(1)), Some(Ordering::Greater));
        assert_eq!(
            compare(&SqlValue::Text("a".into()), &SqlValue::Text("ab".into())),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare(&SqlValue::Bool(false), &SqlValue::Bool(true)),
            Some(Ordering::Less)
        );
        assert_eq!(compare(&SqlValue::Null, &SqlValue::Int32(1)), None);
        assert_eq!(compare(&SqlValue::Int32(1), &SqlValue::Null), None);
        // The promotion edge: i32::MIN against an i64 of the same magnitude.
        assert_eq!(
            compare(&SqlValue::Int32(i32::MIN), &SqlValue::Int64(i64::from(i32::MIN))),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare(&SqlValue::Int32(i32::MIN), &SqlValue::Int64(i64::from(i32::MIN) - 1)),
            Some(Ordering::Greater)
        );
    }

    // ---- NUL and text rules ----

    #[test]
    fn nul_in_text_is_refused_everywhere() {
        assert!(matches!(
            parse_text(oid::TEXT, "a\u{0}b"),
            Err(ValueError::NulInText)
        ));
        assert!(matches!(
            encode_binary_wire(&SqlValue::Text("a\u{0}b".into()), oid::TEXT),
            Err(ValueError::NulInText)
        ));
    }

    // ---- Variant/OID mismatch is a caller bug ----

    #[test]
    fn binary_variant_oid_mismatch_refuses() {
        assert!(matches!(
            encode_binary_wire(&SqlValue::Int64(1), oid::INT4),
            Err(ValueError::InvalidBinary { .. })
        ));
    }
}
