//! The per-database table registry (sql-mvp-design §5): RelId → open engine
//! instance, with the pending-DDL visibility law — a table created inside an
//! open transaction is visible to its CREATOR only until the transaction
//! commits (the catalog's publish/discard ride these transitions; design
//! §8.2).

use std::collections::HashMap;
use std::sync::RwLock;

use cascade_access_api::RelId;
use cascade_types::TxnId;

use crate::Table;

/// One open table: the engine instance and, while its creating transaction
/// is uncommitted, that transaction's top id.
#[derive(Clone)]
pub struct TableEntry {
    /// The open engine instance.
    pub table: Table,
    /// `Some(top)` while the CREATE TABLE that made this entry is
    /// uncommitted; `None` once published (or for non-DDL openings).
    pub owner: Option<TxnId>,
}

/// RelId → open table, per database. Shared by the catalog and executor
/// (`Send + Sync`); single-writer mutations behind one `RwLock` — the
/// registry is touched per statement, never per row.
#[derive(Default)]
pub struct TableRegistry {
    inner: RwLock<HashMap<RelId, TableEntry>>,
    /// The number of entries with `owner: Some(_)` — publish/discard
    /// short-circuit when zero (the overwhelmingly common case: the catalog
    /// calls publish after EVERY commit, and the registry can hold 10k
    /// entries at the density budget — round-1 finding 4).
    pending: std::sync::atomic::AtomicUsize,
}

impl TableRegistry {
    /// A fresh, empty registry.
    pub fn new() -> Self {
        TableRegistry {
            inner: RwLock::new(HashMap::new()),
            pending: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Registers `table` under `rel`. `owner = Some(txn)` marks the entry as
    /// a pending DDL creation: visible to `txn` only until publish/discard.
    pub fn insert(&self, rel: RelId, table: Table, owner: Option<TxnId>) {
        let mut inner = self.inner.write().expect("registry lock");
        // A pending DDL entry is the last line of defense against a
        // duplicate CREATE: overwriting one would strand the first
        // transaction's publish (round-1 finding 2). Re-registering a
        // COMMITTED entry is legitimate (reopen after drop).
        if let Some(existing) = inner.get(&rel) {
            debug_assert!(
                existing.owner.is_none(),
                "registry: RelId {rel:?} overwrites a PENDING DDL entry"
            );
            if existing.owner.is_some() {
                return;
            }
        }
        if owner.is_some() {
            self.pending.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        inner.insert(rel, TableEntry { table, owner });
    }

    /// Resolves `rel` against the committed snapshot; a table this
    /// transaction created and has not committed resolves via its pending
    /// owner (`viewer`). Everyone else sees committed tables only.
    pub fn lookup(&self, rel: RelId, viewer: Option<TxnId>) -> Option<Table> {
        let inner = self.inner.read().expect("registry lock");
        let entry = inner.get(&rel)?;
        match entry.owner {
            // Pending DDL: visible to its creating transaction only.
            Some(owner) if Some(owner) != viewer => None,
            _ => Some(entry.table.clone()),
        }
    }

    /// Removes `rel` (a committed DROP TABLE's registry cleanup). A pending
    /// entry removed here releases its counter slot — a leaked count would
    /// permanently disable the publish/discard short-circuit (round-2 F3).
    pub fn remove(&self, rel: RelId) {
        let mut inner = self.inner.write().expect("registry lock");
        if let Some(entry) = inner.remove(&rel) {
            if entry.owner.is_some() {
                self.pending
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Publish: every entry whose creating transaction was `txn` becomes
    /// committed (its owner flag clears). Called by the engine after the
    /// world's commit succeeded (sql-mvp-design §12.2's call order).
    pub fn publish(&self, txn: TxnId) {
        let mut inner = self.inner.write().expect("registry lock");
        // The counter read happens UNDER the lock: an insert's fetch_add is
        // sequenced-before its lock release, so a concurrent publisher's
        // pre-lock Relaxed read could see a stale 0 and skip a real scan
        // (round-2 F2). The lock's edge makes the read exact.
        if self.pending.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return; // nothing pending — the per-commit common case
        }
        for entry in inner.values_mut() {
            if entry.owner == Some(txn) {
                entry.owner = None;
                self.pending
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Discard: every entry whose creating transaction was `txn` is REMOVED
    /// (the CREATE rolled back — the pending table never existed). Called
    /// after the world's abort.
    pub fn discard(&self, txn: TxnId) {
        let mut inner = self.inner.write().expect("registry lock");
        if self.pending.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return; // same lock-edge reasoning as publish
        }
        inner.retain(|_, entry| {
            if entry.owner == Some(txn) {
                self.pending
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                false
            } else {
                true
            }
        });
    }

    /// The number of open entries (test observable).
    pub fn len(&self) -> usize {
        self.inner.read().expect("registry lock").len()
    }

    /// True when nothing is registered.
    pub fn is_empty(&self) -> bool {
        self.inner.read().expect("registry lock").is_empty()
    }
}



#[cfg(all(test, feature = "fake"))]
mod tests {
    use super::*;
    use cascade_access_api::fake::{FakeConfig, FakeTable, LocatorFlavour};
    use cascade_access_api::{TableDescriptor};
    use static_assertions::assert_impl_all;

    // Round-1 finding 7: the Send+Sync claim is a contract, pinned here —
    // an engine arm holding an Rc would silently break the registry.
    #[test]
    fn registry_is_send_sync() {
        assert_impl_all!(TableRegistry: Send, Sync);
    }

    fn dummy_table() -> Table {
        let desc = TableDescriptor {
            rel: RelId(1),
            kind: cascade_access_api::StorageKind::Iot,
            scope: cascade_types::ScopeId(1),
            schema_version: cascade_txn_api::SchemaVersion(1),
            columns: vec![],
            key: cascade_access_api::KeyShape::None,
            indexes: vec![],
            toast: cascade_access_api::ToastPolicy::Never,
        };
        // An empty-column descriptor fails validate; use one column.
        let desc = TableDescriptor {
            columns: vec![cascade_access_api::ColumnDef {
                id: cascade_access_api::ColId(0),
                ty: cascade_access_api::ColumnType::Int8,
                nullable: true,
            }],
            ..desc
        };
        Table::Fake(
            FakeTable::new(desc, LocatorFlavour::Heap, FakeConfig::default()).expect("valid"),
        )
    }

    // DP-1 — pending-DDL visibility: the creator sees its pending table;
    // nobody else does; publish commits it; discard removes it.
    #[test]
    fn dp1_pending_ddl_visibility() {
        let reg = TableRegistry::new();
        let t = dummy_table();
        let creator = cascade_types::TxnId(7);
        let outsider = cascade_types::TxnId(9);

        reg.insert(RelId(100), t, Some(creator));
        assert!(
            reg.lookup(RelId(100), Some(creator)).is_some(),
            "DP-1: the creator sees its pending table"
        );
        assert!(
            reg.lookup(RelId(100), Some(outsider)).is_none(),
            "DP-1: a non-creator sees nothing"
        );
        assert!(
            reg.lookup(RelId(100), None).is_none(),
            "DP-1: an anonymous viewer sees nothing"
        );

        // Publish: the entry becomes committed — everyone sees it.
        reg.publish(creator);
        assert!(
            reg.lookup(RelId(100), None).is_some(),
            "DP-1: publish commits the entry"
        );
        assert_eq!(reg.len(), 1);

        // Discard: the entry vanishes entirely.
        reg.insert(RelId(101), dummy_table(), Some(outsider));
        assert_eq!(reg.len(), 2);
        reg.discard(outsider);
        assert!(reg.lookup(RelId(101), None).is_none(), "DP-1: discard removes");
        assert_eq!(reg.len(), 1, "DP-1: only the published entry remains");

        reg.remove(RelId(100));
        assert!(reg.is_empty(), "DP-1: remove clears the registry");
    }
}
