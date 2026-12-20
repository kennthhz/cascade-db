//! Row locators and lock keys (access-api design §5.3, C19).

use crate::ids::{IndexId, RelId};
use cascade_txn_api::LockKey;

/// The executor's handle on a row version. Opaque to the executor: it stores
/// it and passes it back, and never matches on it. Valid for the rest of the
/// statement that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowLocator {
    /// The row at a primary key (the IOT flavour).
    Pk(cascade_pgtypes::KeyBytes),
    /// The row at a heap address (the heap flavour).
    Tid(Tid),
}

use crate::ids::Tid;

impl RowLocator {
    /// The lock-manager key for this row version (C19): a tag byte names
    /// what follows, so no promise about catalog id spaces is needed.
    pub fn lock_key(&self, rel: RelId) -> LockKey {
        match self {
            RowLocator::Pk(k) => LockKey {
                space: rel.0,
                key: [[0x00].as_slice(), k.0.as_slice()].concat(),
            },
            RowLocator::Tid(t) => LockKey {
                space: rel.0,
                key: [
                    [0x01].as_slice(),
                    &t.page.segment.0.to_be_bytes(),
                    &t.page.page_no.to_be_bytes(),
                    &t.slot.to_be_bytes(),
                ]
                .concat(),
            },
        }
    }

    /// The locator as an index entry stores it.
    pub fn to_index(&self) -> cascade_pgtypes::Locator {
        match self {
            RowLocator::Pk(k) => cascade_pgtypes::Locator::Pk(k.clone()),
            RowLocator::Tid(t) => cascade_pgtypes::Locator::Heap {
                page_no: t.page.page_no,
                slot: t.slot,
            },
        }
    }
}

/// The lock-manager key for a key in a unique index (the speculative-
/// insertion wait, access layer §6.9). Tag `0x02` (C19).
pub fn index_key_lock(index: IndexId, key: &cascade_pgtypes::KeyBytes) -> LockKey {
    LockKey {
        space: index.0,
        key: [[0x02].as_slice(), key.0.as_slice()].concat(),
    }
}
