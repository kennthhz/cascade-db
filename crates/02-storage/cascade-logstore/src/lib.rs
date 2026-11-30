//! The log store (storage-layer-design.md §5): shared segment files of
//! 4 KiB-aligned flush frames, epochs fenced through durable control
//! extents, retention holders, the §5.7 recovery scan, and the §5.3/5.4
//! slices — bounded recent-log cache, segment reuse, the per-stream
//! flusher.

pub mod drr;
pub mod frame;
pub mod manifest;
pub mod pending;
pub mod store;

pub use store::{Config, LogStore, DEFAULT_CACHE_CAP};
