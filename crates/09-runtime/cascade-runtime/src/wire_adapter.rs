//! Step 2b adapters bridging `cascade-session` (`08-wire`) boundary contracts
//! to `cascade-runtime`'s existing Tier C catalog, auth policy, and
//! drain/reaper/cancel signals.
//!
//! The PLACEMENT half of `ConnectionPlacer` lives in the router (it owns the
//! routes and the §5.2 composite pick); this module carries the credential
//! and runtime-hook halves.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use cascade_pgwire::ScramVerifier;
use cascade_session::{CoreId, CredentialSource, DatabaseId, RoleRecord, RoleSecret, SessionRt};

use crate::scram::AuthPolicy;

/// Bridges `cascade-runtime`'s `AuthPolicy` to `cascade_session::CredentialSource`.
/// Trust mode admits EVERY user (dev mode, FR-9); SCRAM mode admits only the
/// configured verifiers. An unknown user in SCRAM mode returns `None`, which
/// the session layer answers with the mock SCRAM exchange + `28P01`
/// (enumeration resistance — real PostgreSQL's behavior for SCRAM).
pub struct RuntimeCredAdapter {
    roles: std::collections::HashMap<String, RoleRecord>,
    trust: bool,
    server_version: String,
}

impl RuntimeCredAdapter {
    pub fn from_auth_policy(policy: &AuthPolicy, server_version: impl Into<String>) -> Self {
        let ver = server_version.into();
        let mut roles = std::collections::HashMap::new();
        let mut trust = false;
        match policy {
            AuthPolicy::Trust => trust = true,
            AuthPolicy::ScramSha256(users) => {
                for u in users.values() {
                    let verifier = ScramVerifier {
                        iterations: u.verifier.iters,
                        salt: u.verifier.salt.clone(),
                        stored_key: u.verifier.stored_key,
                        server_key: u.verifier.server_key,
                    };
                    roles.insert(
                        u.name.clone(),
                        RoleRecord {
                            secret: RoleSecret::Scram(verifier),
                            is_superuser: true,
                            is_monitor: true,
                            server_version: ver.clone(),
                        },
                    );
                }
            }
        }
        Self {
            roles,
            trust,
            server_version: ver,
        }
    }
}

impl CredentialSource for RuntimeCredAdapter {
    fn lookup_role(&self, _db_id: DatabaseId, user: &str) -> Option<RoleRecord> {
        if let Some(r) = self.roles.get(user) {
            return Some(r.clone());
        }
        self.trust.then(|| RoleRecord {
            secret: RoleSecret::Trust,
            is_superuser: true,
            is_monitor: true,
            server_version: self.server_version.clone(),
        })
    }
}

/// Bridges `cascade-runtime`'s drain flag, cancel flag, and monotonic clock
/// to `SessionRt` — one instance per SESSION (the cancel flag is the
/// session's own `CancelRegistry` slot). `is_reaped` composes the cancel
/// flag: a dispatched `CancelRequest` closes the session through the same
/// silent-exit path as a reaper condemnation.
pub struct RuntimeRtAdapter {
    core: CoreId,
    boot: Instant,
    draining: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl RuntimeRtAdapter {
    pub fn new(core: CoreId, draining: Arc<AtomicBool>, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            core,
            boot: Instant::now(),
            draining,
            cancelled,
        }
    }
}

impl SessionRt for RuntimeRtAdapter {
    fn core(&self) -> CoreId {
        self.core
    }

    fn now_ms(&self) -> u64 {
        self.boot.elapsed().as_millis() as u64
    }

    fn should_yield(&self) -> bool {
        false
    }

    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    fn is_reaped(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn record_phase(&self, _phase: &'static str) {}
}

/// Fills `WireRng` requests from the OS entropy source — production
/// cancel secrets and MD5 salts are non-deterministic. (Deterministic
/// seeds belong to `cascade-sim`, a later wiring.)
pub struct OsWireRng;

impl cascade_pgwire::WireRng for OsWireRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        use rand::RngCore;
        rand::rngs::OsRng.fill_bytes(dest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_session::SessionIntent;

    #[test]
    fn trust_adapter_admits_any_user_scram_adapter_only_configured() {
        let verifier = crate::scram::ScramVerifier::for_password("pw", [7u8; 16], 4096);
        let mut users = std::collections::HashMap::new();
        users.insert(
            "alice".to_string(),
            crate::scram::AuthedUser {
                name: "alice".into(),
                verifier,
            },
        );
        let scram = RuntimeCredAdapter::from_auth_policy(&AuthPolicy::ScramSha256(users), "18.1");
        assert!(scram.lookup_role(DatabaseId(1), "alice").is_some());
        assert!(scram.lookup_role(DatabaseId(1), "mallory").is_none());

        let trust = RuntimeCredAdapter::from_auth_policy(&AuthPolicy::Trust, "18.1");
        assert!(trust.lookup_role(DatabaseId(1), "anybody").is_some());
        let _ = SessionIntent::ReadWrite;
    }

    #[test]
    fn rt_adapter_reflects_drain_and_cancel_flags() {
        let draining = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let rt = RuntimeRtAdapter::new(CoreId(1), draining.clone(), cancelled.clone());
        assert_eq!(rt.core(), CoreId(1));
        assert!(!rt.is_draining());
        assert!(!rt.is_reaped());

        draining.store(true, Ordering::Release);
        cancelled.store(true, Ordering::Release);
        assert!(rt.is_draining());
        assert!(rt.is_reaped());
    }
}
