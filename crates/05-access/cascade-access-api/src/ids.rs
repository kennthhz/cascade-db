//! Identifiers and addresses (access-api design §5.1).

/// A relation's stable id, assigned by the catalog and never reused (§11 X7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelId(pub u64);

/// An index's stable id, assigned by the catalog and never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexId(pub u64);

/// A column's position in the table's column list (0-based), stable for the
/// descriptor's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColId(pub u16);

/// Which engine stores a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageKind {
    /// The index-organized engine (the default for keyed tables).
    Iot,
    /// The heap engine (tables without a primary key).
    Heap,
}

/// The planner's name for one table in one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableHandle {
    /// The relation.
    pub rel: RelId,
    /// The writing scope holding it.
    pub scope: cascade_types::ScopeId,
}

/// A heap row address, in memory. On disk and in index entries it is packed
/// relation-locally as `Locator::Heap { page_no, slot }`; the segment comes
/// from the table's descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tid {
    /// The page holding the row.
    pub page: cascade_types::PageId,
    /// The slot on that page.
    pub slot: u16,
}
