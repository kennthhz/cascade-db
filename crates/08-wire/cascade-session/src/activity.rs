//! Per-core Tier A `pg_stat_activity` table (zero hot-path atomics, FR-7.3).

use std::{cell::RefCell, collections::HashMap, marker::PhantomData, rc::Rc};

use crate::contracts::DatabaseId;

/// Snapshot row exposed by `pg_stat_activity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityRow {
    pub pid: i32,
    pub db_id: DatabaseId,
    pub user: String,
    pub application_name: String,
    pub state: &'static str,
    pub query: String,
}

/// Tier A (`!Send`) per-core activity table; updated with zero atomics on the query hot path.
#[derive(Default)]
pub struct CoreActivityTable {
    rows: RefCell<HashMap<i32, ActivityRow>>,
    _not_send: PhantomData<Rc<()>>,
}

/// RAII guard that removes the session's `pg_stat_activity` row on drop/unwind.
pub struct ActivityGuard {
    table: Rc<CoreActivityTable>,
    pid: i32,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.table.rows.borrow_mut().remove(&self.pid);
    }
}

impl CoreActivityTable {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    pub fn register(self: &Rc<Self>, row: ActivityRow) -> ActivityGuard {
        let pid = row.pid;
        self.rows.borrow_mut().insert(pid, row);
        ActivityGuard {
            table: self.clone(),
            pid,
        }
    }

    pub fn set_query(&self, pid: i32, state: &'static str, query: &str) {
        if let Some(row) = self.rows.borrow_mut().get_mut(&pid) {
            row.state = state;
            row.query.clear();
            row.query.push_str(query);
        }
    }

    /// Produces a snapshot of this core's rows, filtered to `caller_db` unless `is_monitor`.
    pub fn snapshot(&self, caller_db: DatabaseId, is_monitor: bool) -> Vec<ActivityRow> {
        self.rows
            .borrow()
            .values()
            .filter(|r| is_monitor || r.db_id == caller_db)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::assert_not_impl_any;

    assert_not_impl_any!(CoreActivityTable: Send, Sync);

    #[test]
    fn activity_table_filters_by_database_unless_monitor_and_cleans_up_on_drop() {
        let tbl = CoreActivityTable::new();
        let _g1 = tbl.register(ActivityRow {
            pid: 1,
            db_id: DatabaseId(10),
            user: "alice".into(),
            application_name: "psql".into(),
            state: "active",
            query: "SELECT 1".into(),
        });
        let g2 = tbl.register(ActivityRow {
            pid: 2,
            db_id: DatabaseId(20),
            user: "bob".into(),
            application_name: "app".into(),
            state: "idle",
            query: "".into(),
        });

        assert_eq!(tbl.snapshot(DatabaseId(10), false).len(), 1);
        assert_eq!(tbl.snapshot(DatabaseId(10), true).len(), 2);

        drop(g2);
        assert_eq!(tbl.snapshot(DatabaseId(10), true).len(), 1);
    }
}
