//! Per-core PostgreSQL session host, acceptor, placement, cancellation, and `pg_stat_activity`.
//!
//! See `../AI/wire-requirements.md` and `../AI/wire-design.md`.

pub mod acceptor;
pub mod activity;
pub mod cancel;
pub mod config;
pub mod contracts;
pub mod protocol;
pub mod proxy;
pub mod session;
pub mod split;
pub mod state;
#[cfg(test)]
pub mod testutil;

pub use acceptor::{AcceptAction, Acceptor};
pub use activity::{ActivityGuard, ActivityRow, CoreActivityTable};
pub use cancel::{CancelGuard, CancelRegistry, CancelRoute};
pub use config::{ConnGaugeGuard, HandoffPayload, InFlightGuard, SessionConfig, TcpKeepaliveConfig};
pub use contracts::{
    ConnectionPlacer, CoreId, CredentialSource, DatabaseId, ExecOutcome, NodeId, OpCtx, ParsedPlan,
    Placement, QueryService, RoleRecord, RoleSecret, SessionIntent, SessionResult, SessionRt,
    UsageSink,
};
pub use proxy::{ProxyHeader, forward_one_way};
pub use session::{ReapWatch, Session};
pub use state::{GucStore, PortalEntry, PreparedEntry, PreparedRegistry, SessionState};
