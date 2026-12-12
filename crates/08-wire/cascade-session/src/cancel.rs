//! Cross-core & cross-node query cancellation registry (`Send + Sync`, FR-6.1).
//!
//! Supports both protocol 3.0 (bit-packed 32-bit `pid` + 32-bit `secret`) and
//! PG 18 protocol 3.2 (26-byte variable-length cancel key: node + core + slot + 16B secret).

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use cascade_pgwire::{CancelKey, ProtocolVersion, WireRng};
use subtle::ConstantTimeEq;

use crate::contracts::{CoreId, NodeId};

struct CancelSlot {
    core: CoreId,
    secret_v30: Option<i32>,
    secret_v32: Option<[u8; 16]>,
    cancelled: Arc<AtomicBool>,
}

/// `Send + Sync` registry of active sessions' cancellation keys.
pub struct CancelRegistry {
    node_id: NodeId,
    next_slot: AtomicU32,
    slots: Mutex<HashMap<u32, CancelSlot>>,
}

/// RAII guard that unregisters the cancel slot when the session exits or panics.
pub struct CancelGuard {
    registry: Arc<CancelRegistry>,
    slot: u32,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.registry.slots.lock().unwrap().remove(&self.slot);
    }
}

/// Routing result when inspecting an incoming `CancelKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelRoute {
    Local(CoreId),
    Remote(NodeId),
    Invalid,
}

impl CancelRegistry {
    pub fn new(node_id: NodeId) -> Arc<Self> {
        Arc::new(Self {
            node_id,
            next_slot: AtomicU32::new(1),
            slots: Mutex::new(HashMap::new()),
        })
    }

    /// Registers a session and returns `(CancelKey, cancelled_flag, CancelGuard)`.
    pub fn register(
        self: &Arc<Self>,
        core: CoreId,
        version: ProtocolVersion,
        rng: &mut dyn WireRng,
    ) -> (CancelKey, Arc<AtomicBool>, CancelGuard) {
        let mut slots = self.slots.lock().unwrap();
        let slot = loop {
            let candidate = self.next_slot.fetch_add(1, Ordering::Relaxed) & 0x3FFFF;
            if candidate != 0 && !slots.contains_key(&candidate) {
                break candidate;
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));

        let (key, entry) = match version {
            ProtocolVersion::V3_0 => {
                let mut sb = [0u8; 4];
                rng.fill_bytes(&mut sb);
                let secret = i32::from_be_bytes(sb);
                let pid = (((self.node_id.0 & 0x3FFF) << 18) | slot) as i32;
                (
                    CancelKey::V3_0 { pid, secret },
                    CancelSlot {
                        core,
                        secret_v30: Some(secret),
                        secret_v32: None,
                        cancelled: cancelled.clone(),
                    },
                )
            }
            _ => {
                let mut secret = [0u8; 16];
                rng.fill_bytes(&mut secret);
                let mut key = Vec::with_capacity(26);
                key.extend_from_slice(&self.node_id.0.to_be_bytes());
                key.extend_from_slice(&core.0.to_be_bytes());
                key.extend_from_slice(&slot.to_be_bytes());
                key.extend_from_slice(&secret);
                (
                    CancelKey::V3_2 { key },
                    CancelSlot {
                        core,
                        secret_v30: None,
                        secret_v32: Some(secret),
                        cancelled: cancelled.clone(),
                    },
                )
            }
        };

        slots.insert(slot, entry);
        let guard = CancelGuard {
            registry: self.clone(),
            slot,
        };
        (key, cancelled, guard)
    }

    /// Validates `key` in constant time and signals cancellation if owned by this node,
    /// or returns `CancelRoute::Remote(node_id)` if owned by another node.
    pub fn dispatch(&self, key: &CancelKey) -> CancelRoute {
        match key {
            CancelKey::V3_0 { pid, secret } => {
                let raw = *pid as u32;
                let target_node = NodeId((raw >> 18) & 0x3FFF);
                if target_node != self.node_id {
                    return CancelRoute::Remote(target_node);
                }
                let slot = raw & 0x3FFFF;
                let slots = self.slots.lock().unwrap();
                let Some(entry) = slots.get(&slot) else {
                    return CancelRoute::Invalid;
                };
                if let Some(expected) = entry.secret_v30 {
                    if secret.to_be_bytes().ct_eq(&expected.to_be_bytes()).unwrap_u8() == 1 {
                        entry.cancelled.store(true, Ordering::Release);
                        return CancelRoute::Local(entry.core);
                    }
                }
                CancelRoute::Invalid
            }
            CancelKey::V3_2 { key } => {
                if key.len() != 26 {
                    return CancelRoute::Invalid;
                }
                let target_node = NodeId(u32::from_be_bytes(key[0..4].try_into().unwrap()));
                if target_node != self.node_id {
                    return CancelRoute::Remote(target_node);
                }
                let slot = u32::from_be_bytes(key[6..10].try_into().unwrap());
                let secret = &key[10..26];
                let slots = self.slots.lock().unwrap();
                let Some(entry) = slots.get(&slot) else {
                    return CancelRoute::Invalid;
                };
                if let Some(expected) = entry.secret_v32 {
                    if secret.ct_eq(&expected).unwrap_u8() == 1 {
                        entry.cancelled.store(true, Ordering::Release);
                        return CancelRoute::Local(entry.core);
                    }
                }
                CancelRoute::Invalid
            }
            _ => CancelRoute::Invalid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_pgwire::testutil::SeededRng;
    use static_assertions::assert_impl_all;

    assert_impl_all!(CancelRegistry: Send, Sync);

    #[test]
    fn cancel_v30_and_v32_local_remote_and_bad_secret() {
        let mut rng = SeededRng::new(77);
        let reg = CancelRegistry::new(NodeId(5));

        // Protocol 3.0 local cancel
        let (k30, flag30, _g30) = reg.register(CoreId(2), ProtocolVersion::V3_0, &mut rng);
        assert!(!flag30.load(Ordering::Acquire));
        assert_eq!(reg.dispatch(&k30), CancelRoute::Local(CoreId(2)));
        assert!(flag30.load(Ordering::Acquire));

        // Protocol 3.2 local cancel + wrong secret rejected
        let (k32, flag32, _g32) = reg.register(CoreId(3), ProtocolVersion::V3_2, &mut rng);
        if let CancelKey::V3_2 { mut key } = k32.clone() {
            key[25] ^= 0xff;
            assert_eq!(reg.dispatch(&CancelKey::V3_2 { key }), CancelRoute::Invalid);
            assert!(!flag32.load(Ordering::Acquire));
        }
        assert_eq!(reg.dispatch(&k32), CancelRoute::Local(CoreId(3)));
        assert!(flag32.load(Ordering::Acquire));

        // Remote node routing
        let other = CancelRegistry::new(NodeId(9));
        let (k_remote, _, _gr) = other.register(CoreId(1), ProtocolVersion::V3_2, &mut rng);
        assert_eq!(reg.dispatch(&k_remote), CancelRoute::Remote(NodeId(9)));
    }
}
