//! Per-core (`!Send`) session state: transaction status, `OpCtx`, prepared/portals, GUCs.

pub mod guc;
pub mod prepared;

pub use guc::GucStore;
pub use prepared::{PortalEntry, PreparedEntry, PreparedRegistry};

use cascade_pgwire::TxnStatus;

use crate::contracts::{DatabaseId, OpCtx};

/// Lock-free per-connection state owned by a single worker core.
pub struct SessionState {
    pub db_id: DatabaseId,
    pub user: String,
    pub read_only: bool,
    pub txn_status: TxnStatus,
    pub prepared: PreparedRegistry,
    pub gucs: GucStore,
    pub ctx: OpCtx,
}

impl SessionState {
    pub fn new(
        db_id: DatabaseId,
        user: String,
        read_only: bool,
        startup_params: &[(String, String)],
    ) -> Self {
        let mut gucs = GucStore::new();
        let mut traceparent = None;
        for (k, v) in startup_params {
            if k == "application_name" {
                traceparent = extract_w3c_traceparent(v);
            }
            gucs.set_startup(k, v);
        }
        Self {
            db_id,
            user,
            read_only,
            txn_status: TxnStatus::Idle,
            prepared: PreparedRegistry::new(),
            gucs,
            ctx: OpCtx {
                db_id,
                tenant_id: None,
                traceparent,
                deadline_ms: None,
            },
        }
    }

    /// Handles `DISCARD ALL` (FR-5.4): clears prepared statements, portals, and resets GUCs.
    pub fn discard_all(&mut self) -> Vec<(String, String)> {
        self.prepared.deallocate_all();
        self.prepared.close_all_portals();
        self.gucs.reset_all()
    }
}

/// Extracts a W3C `traceparent` (`00-<32hex>-<16hex>-<2hex>`) from `application_name` if present.
pub fn extract_w3c_traceparent(app_name: &str) -> Option<String> {
    for tok in app_name.split_whitespace() {
        let candidate = tok.strip_prefix("traceparent=").unwrap_or(tok);
        let parts: Vec<&str> = candidate.split('-').collect();
        if parts.len() == 4
            && parts[0].len() == 2
            && parts[1].len() == 32
            && parts[2].len() == 16
            && parts[3].len() == 2
            && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_w3c_traceparent_from_application_name() {
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            extract_w3c_traceparent(&format!("myapp traceparent={tp}")).as_deref(),
            Some(tp)
        );
        assert_eq!(extract_w3c_traceparent("psql"), None);
    }

    #[test]
    fn discard_all_clears_statements_portals_and_resets_gucs() {
        let mut st = SessionState::new(
            DatabaseId(1),
            "alice".into(),
            false,
            &[("TimeZone".into(), "UTC".into())],
        );
        st.gucs.set("TimeZone", "America/New_York", false);
        let diffs = st.discard_all();
        assert!(diffs.contains(&("TimeZone".into(), "UTC".into())));
    }
}
