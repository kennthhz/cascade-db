//! Rows, values, projections (access-api design §5.2, with the Int32 delta
//! from sql-mvp-design §4).

use crate::ids::ColId;

/// One column value. Grows with the type layer (§11 X4); the MVP set adds
/// `Int32` beside `Int64` (sql-mvp-design D2's Int32 resolution).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Datum {
    /// SQL NULL.
    Null,
    /// `int4` (wire OID 23).
    Int32(i32),
    /// `int8` (wire OID 20).
    Int64(i64),
    /// `text` (wire OID 25); interior NULs are refused upstream.
    Text(String),
    /// `bool` (wire OID 16).
    Bool(bool),
}

/// A column's declared type. Mirrors [`Datum`] (C22: local so the A7 key
/// exception stays limited to the key contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColumnType {
    /// `int4`.
    Int4,
    /// `int8`.
    Int8,
    /// `text` (C collation; other collations refused at DDL per D-9g).
    Text,
    /// `bool`.
    Bool,
}

impl ColumnType {
    /// The wire type OID (PostgreSQL's reserved range).
    pub fn oid(self) -> u32 {
        match self {
            ColumnType::Int4 => 23,
            ColumnType::Int8 => 20,
            ColumnType::Text => 25,
            ColumnType::Bool => 16,
        }
    }

    /// The type name as PostgreSQL spells it.
    pub fn name(self) -> &'static str {
        match self {
            ColumnType::Int4 => "integer",
            ColumnType::Int8 => "bigint",
            ColumnType::Text => "text",
            ColumnType::Bool => "boolean",
        }
    }
}

/// One value per column, in column order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row(pub Vec<Datum>);

/// The columns a read returns, in the order it returns them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projection(pub Vec<ColId>);

/// The columns an update changed. Engines use it to decide HOT, key change
/// and index work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSet(pub Vec<ColId>);

/// A decoded, owned copy of the projected columns of one visible row
/// version. `values[i]` is the column `proj.0[i]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRef {
    /// One datum per projected column.
    pub values: Vec<Datum>,
}

impl Projection {
    /// Every column, in order — `SELECT *`.
    pub fn all(n_cols: u16) -> Projection {
        Projection((0..n_cols).map(ColId).collect())
    }
}

impl ColumnSet {
    /// Does the changed set include `c`?
    pub fn contains(&self, c: ColId) -> bool {
        self.0.contains(&c)
    }
}

impl Row {
    /// The projected columns of this row, in projection order.
    pub fn project(&self, p: &Projection) -> RowRef {
        RowRef {
            values: p.0.iter().map(|c| self.0[c.0 as usize].clone()).collect(),
        }
    }
}
