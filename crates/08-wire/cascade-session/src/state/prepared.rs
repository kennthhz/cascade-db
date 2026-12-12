//! Prepared statement and portal registries (FR-3.2, FR-3.4).

use std::collections::HashMap;

use cascade_pgwire::{ErrorFields, FormatCode};

use crate::contracts::{ParsedPlan, SessionResult};

#[derive(Debug, Clone)]
pub struct PreparedEntry {
    pub sql: String,
    pub plan: ParsedPlan,
}

#[derive(Debug, Clone)]
pub struct PortalEntry {
    pub sql: String,
    pub plan: ParsedPlan,
    pub params: Vec<Option<Vec<u8>>>,
    pub result_formats: Vec<FormatCode>,
    pub cursor_offset: usize,
    pub with_hold: bool,
}

/// Per-connection prepared statement and portal tables.
#[derive(Debug, Default)]
pub struct PreparedRegistry {
    statements: HashMap<String, PreparedEntry>,
    portals: HashMap<String, PortalEntry>,
}

impl PreparedRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a prepared statement.
    /// Unnamed (`""`) silently overwrites; named duplicate returns `42P05`.
    pub fn insert_statement(
        &mut self,
        name: String,
        entry: PreparedEntry,
    ) -> SessionResult<()> {
        if !name.is_empty() && self.statements.contains_key(&name) {
            return Err(Box::new(ErrorFields::error(
                "42P05",
                format!("prepared statement \"{name}\" already exists"),
            )));
        }
        self.statements.insert(name, entry);
        Ok(())
    }

    pub fn get_statement(&self, name: &str) -> SessionResult<&PreparedEntry> {
        self.statements.get(name).ok_or_else(|| {
            Box::new(ErrorFields::error(
                "26000",
                format!("prepared statement \"{name}\" does not exist"),
            ))
        })
    }

    pub fn get_statement_mut(&mut self, name: &str) -> Option<&mut PreparedEntry> {
        self.statements.get_mut(name)
    }

    /// Closing a nonexistent statement succeeds (PostgreSQL semantics).
    pub fn close_statement(&mut self, name: &str) {
        self.statements.remove(name);
    }

    pub fn deallocate_all(&mut self) {
        self.statements.clear();
    }

    /// Inserts a portal.
    /// Unnamed (`""`) silently overwrites; named duplicate returns `42P03`.
    pub fn insert_portal(&mut self, name: String, entry: PortalEntry) -> SessionResult<()> {
        if !name.is_empty() && self.portals.contains_key(&name) {
            return Err(Box::new(ErrorFields::error(
                "42P03",
                format!("cursor \"{name}\" already exists"),
            )));
        }
        self.portals.insert(name, entry);
        Ok(())
    }

    pub fn get_portal(&self, name: &str) -> SessionResult<&PortalEntry> {
        self.portals.get(name).ok_or_else(|| {
            Box::new(ErrorFields::error(
                "34000",
                format!("portal \"{name}\" does not exist"),
            ))
        })
    }

    pub fn get_portal_mut(&mut self, name: &str) -> SessionResult<&mut PortalEntry> {
        self.portals.get_mut(name).ok_or_else(|| {
            Box::new(ErrorFields::error(
                "34000",
                format!("portal \"{name}\" does not exist"),
            ))
        })
    }

    /// Closing a nonexistent portal succeeds (PostgreSQL semantics).
    pub fn close_portal(&mut self, name: &str) {
        self.portals.remove(name);
    }

    /// Closes all non-`WITH HOLD` portals at transaction end.
    pub fn close_transaction_portals(&mut self) {
        self.portals.retain(|_, p| p.with_hold);
    }

    pub fn close_all_portals(&mut self) {
        self.portals.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_plan(ver: u64) -> ParsedPlan {
        ParsedPlan {
            param_types: vec![],
            fields: vec![],
            schema_version: ver,
            is_write: false,
            is_non_transactional: false,
            is_copy_in: None,
            is_copy_out: None,
        }
    }

    #[test]
    fn unnamed_overwrites_named_rejects_duplicate_and_close_is_noop() {
        let mut reg = PreparedRegistry::new();
        let e = PreparedEntry {
            sql: "SELECT 1".into(),
            plan: dummy_plan(1),
        };
        reg.insert_statement("".into(), e.clone()).unwrap();
        reg.insert_statement("".into(), e.clone()).unwrap(); // unnamed overwrites

        reg.insert_statement("s1".into(), e.clone()).unwrap();
        assert_eq!(reg.insert_statement("s1".into(), e).unwrap_err().code, "42P05");

        // Close nonexistent succeeds without error
        reg.close_statement("does_not_exist");
        reg.close_portal("does_not_exist");

        let p = PortalEntry {
            sql: "SELECT 1".into(),
            plan: dummy_plan(1),
            params: vec![],
            result_formats: vec![],
            cursor_offset: 0,
            with_hold: false,
        };
        reg.insert_portal("".into(), p.clone()).unwrap();
        reg.insert_portal("".into(), p.clone()).unwrap();
        reg.insert_portal("p1".into(), p.clone()).unwrap();
        assert_eq!(reg.insert_portal("p1".into(), p).unwrap_err().code, "42P03");

        // Transaction end closes non-hold portals
        reg.close_transaction_portals();
        assert_eq!(reg.get_portal("p1").unwrap_err().code, "34000");
        assert!(reg.get_statement("s1").is_ok()); // named stmt survives txn
    }
}
