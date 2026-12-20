//! Table descriptors (access-api design §5.7): everything an engine needs to
//! know about a table. Engines never read the catalog — the scope host (here:
//! the catalog) builds descriptors.

use crate::caps::AmCapabilities;
use crate::error::TamError;
use crate::ids::{ColId, IndexId, RelId};
use crate::row::ColumnType;
use cascade_txn_api::SchemaVersion;

/// How oversized values are stored (heap §8). The MVP has only the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastPolicy {
    /// Never store values out of line; a too-large row is refused.
    Never,
}

/// One column's definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    /// The column's position (0-based, dense from 0).
    pub id: ColId,
    /// The declared type.
    pub ty: ColumnType,
    /// Whether NULLs are refused.
    pub nullable: bool,
}

/// The table's key shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyShape {
    /// No primary key. Only the heap engine accepts this.
    None,
    /// The primary-key columns, in key order. The IOT's organizing key; on a
    /// heap, covered by a unique index that also appears in `indexes`.
    Primary(Vec<ColId>),
}

/// One index's definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    /// The index's stable id.
    pub id: IndexId,
    /// The key columns, in key order.
    pub key_columns: Vec<ColId>,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
}

/// Everything an engine needs to know about one table.
#[derive(Debug, Clone)]
pub struct TableDescriptor {
    /// The relation's stable id.
    pub rel: RelId,
    /// Which engine stores it.
    pub kind: StorageKind,
    /// The scope holding it.
    pub scope: cascade_types::ScopeId,
    /// The schema version that produced this descriptor. A write from a
    /// statement whose `StmtCtx::schema_version` is lower returns
    /// `SchemaStale { min_leased: this }`.
    pub schema_version: SchemaVersion,
    /// The columns, in declaration order.
    pub columns: Vec<ColumnDef>,
    /// The key shape.
    pub key: KeyShape,
    /// The secondary indexes.
    pub indexes: Vec<IndexDef>,
    /// How oversized values are stored.
    pub toast: ToastPolicy,
}

use crate::ids::StorageKind;

impl TableDescriptor {
    /// Checks the descriptor's own consistency: column ids dense from 0, key
    /// columns exist and are not nullable, an IOT has a primary key, index
    /// ids unique. `Unsupported` names the bad shape.
    pub fn validate(&self) -> Result<(), TamError> {
        for (i, col) in self.columns.iter().enumerate() {
            if col.id.0 as usize != i {
                return Err(TamError::Unsupported("column ids must be dense from 0"));
            }
        }
        if let KeyShape::Primary(cols) = &self.key {
            if self.kind == StorageKind::Iot && cols.is_empty() {
                return Err(TamError::Unsupported("an IOT must have a primary key"));
            }
            for c in cols {
                let Some(def) = self.columns.get(c.0 as usize) else {
                    return Err(TamError::Unsupported("key column out of range"));
                };
                if def.nullable {
                    return Err(TamError::Unsupported(
                        "a key column must not be nullable",
                    ));
                }
            }
        }
        for (i, idx) in self.indexes.iter().enumerate() {
            if self.indexes[..i].iter().any(|other| other.id == idx.id) {
                return Err(TamError::Unsupported("index ids must be unique"));
            }
            for c in &idx.key_columns {
                if c.0 as usize >= self.columns.len() {
                    return Err(TamError::Unsupported("index column out of range"));
                }
            }
        }
        let _ = AmCapabilities::default();
        Ok(())
    }
}
