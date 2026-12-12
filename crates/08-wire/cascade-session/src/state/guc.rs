//! Transaction- and savepoint-aware GUC store (FR-5.3).

use std::collections::HashMap;

/// Tracked GUCs that emit `ParameterStatus` when changed or reverted.
const TRACKED_GUCS: &[&str] = &[
    "TimeZone",
    "DateStyle",
    "client_encoding",
    "application_name",
    "default_transaction_read_only",
    "standard_conforming_strings",
];

#[derive(Debug, Clone)]
struct UndoEntry {
    key: String,
    prev: Option<String>,
    local_only: bool,
}

/// Per-session GUC store supporting `SET`, `SET LOCAL`, transaction rollback, and `RESET ALL`.
#[derive(Debug, Default)]
pub struct GucStore {
    defaults: HashMap<String, String>,
    current: HashMap<String, String>,
    txn_stack: Vec<UndoEntry>,
}

impl GucStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_startup(&mut self, key: &str, value: &str) {
        self.defaults.insert(key.to_owned(), value.to_owned());
        self.current.insert(key.to_owned(), value.to_owned());
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.current.get(key).map(String::as_str)
    }

    /// Sets a GUC. Returns `Some((key, value))` if `ParameterStatus` should be emitted.
    pub fn set(&mut self, key: &str, value: &str, local_only: bool) -> Option<(String, String)> {
        let prev = self.current.insert(key.to_owned(), value.to_owned());
        self.txn_stack.push(UndoEntry {
            key: key.to_owned(),
            prev,
            local_only,
        });
        if is_tracked(key) {
            Some((key.to_owned(), value.to_owned()))
        } else {
            None
        }
    }

    /// Commits the current transaction: reverts `SET LOCAL` entries and returns `ParameterStatus` diffs.
    pub fn on_commit(&mut self) -> Vec<(String, String)> {
        let mut diffs = Vec::new();
        while let Some(entry) = self.txn_stack.pop() {
            if entry.local_only {
                self.restore_entry(entry, &mut diffs);
            }
        }
        diffs
    }

    /// Rolls back the current transaction: reverts BOTH `SET` and `SET LOCAL` entries.
    pub fn on_rollback(&mut self) -> Vec<(String, String)> {
        let mut diffs = Vec::new();
        while let Some(entry) = self.txn_stack.pop() {
            self.restore_entry(entry, &mut diffs);
        }
        diffs
    }

    /// Resets all GUCs to their startup defaults (`RESET ALL` / `DISCARD ALL`).
    pub fn reset_all(&mut self) -> Vec<(String, String)> {
        self.txn_stack.clear();
        let mut diffs = Vec::new();
        let keys: Vec<String> = self.current.keys().cloned().collect();
        for k in keys {
            let def = self.defaults.get(&k).cloned();
            if self.current.get(&k) != def.as_ref() {
                match def {
                    Some(v) => {
                        self.current.insert(k.clone(), v.clone());
                        if is_tracked(&k) {
                            diffs.push((k, v));
                        }
                    }
                    None => {
                        self.current.remove(&k);
                    }
                }
            }
        }
        diffs
    }

    fn restore_entry(&mut self, entry: UndoEntry, diffs: &mut Vec<(String, String)>) {
        match entry.prev {
            Some(v) => {
                self.current.insert(entry.key.clone(), v.clone());
                if is_tracked(&entry.key) {
                    diffs.push((entry.key, v));
                }
            }
            None => {
                self.current.remove(&entry.key);
            }
        }
    }
}

fn is_tracked(key: &str) -> bool {
    TRACKED_GUCS.iter().any(|t| t.eq_ignore_ascii_case(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_set_local_revert_correctly_on_commit_and_rollback() {
        let mut g = GucStore::new();
        g.set_startup("TimeZone", "UTC");

        // SET LOCAL reverts on commit
        let diff = g.set("TimeZone", "PST", true);
        assert_eq!(diff, Some(("TimeZone".into(), "PST".into())));
        let commit_diffs = g.on_commit();
        assert_eq!(commit_diffs, vec![("TimeZone".into(), "UTC".into())]);
        assert_eq!(g.get("TimeZone"), Some("UTC"));

        // SET reverts on rollback
        g.set("TimeZone", "EST", false);
        let rb_diffs = g.on_rollback();
        assert_eq!(rb_diffs, vec![("TimeZone".into(), "UTC".into())]);
        assert_eq!(g.get("TimeZone"), Some("UTC"));

        // SET persists on commit
        g.set("TimeZone", "CET", false);
        assert!(g.on_commit().is_empty());
        assert_eq!(g.get("TimeZone"), Some("CET"));
    }
}
