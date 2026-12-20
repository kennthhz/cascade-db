//! # cascade-memkit — the working-memory kit (L0)
//!
//! Every byte that is not a page is one of four memory classes
//! (memory-requirements FR-3.1); this crate is the L0 toolkit for the three
//! that are not pre-allocated regions. The class system:
//!
//! | Class | What lives there | Management |
//! |---|---|---|
//! | **F — fixed substrate** | Bytes whose geometry is fixed at boot, or that NUMA/I-O machinery owns as raw memory | Pre-allocated mappings, pre-faulted, registered in the ledger ([`ledger`]). Owned by the BPM/storage/runtime, counted here. |
//! | **D — dynamic working memory** | Statement- and session-shaped bytes | Rust owns lifetimes; [`arena`] owns wholesale free and the cap; [`meter`] counts bytes |
//! | **S — capped caches** | Collections that grow with use | Rust-owned, hard entry/byte cap + eviction at birth |
//! | **T — transient unbounded work** | Data-dependent operators | Declared work-memory cap; spills to `TempStore` at the cap |
//!
//! **Every allocation site names its class and its cap at birth.** Uncapped
//! growth is a review-blocking defect.
//!
//! ## The failure model (FR-3.5)
//!
//! Allocation failure is a value: [`error::MemError`], never
//! `handle_alloc_error`/abort/panic. The workspace-wide clippy ban lives in
//! `clippy.toml` at the repo root; the single sanctioned site is
//! `cascade-types::AlignedBuf` (L0's allocator adapter).
//!
//! ## Module map (design §6; the crate is built task by task — T6.1 is the
//! scaffold, so everything but [`error`] is a typed stub)
//!
//! - [`arena`] — `CoreArena`, the per-statement bump arena (FR-3.2, T6.2).
//! - [`pool`] — `BufPool`/`PooledBuf`, per-core recycled buffers (FR-3.3, T6.3).
//! - [`meter`] — `MemMeter`, byte gauges + session admission (FR-3.4/FR-5.4, T6.4).
//! - [`ledger`] — `MemLedger`, the boot-time budget check (FR-4.1, T7.1).
//! - [`view`] — `MemSysView`, the memory sysviews (FR-6.1/6.3/6.4, T7.3).

#![deny(missing_docs)]

pub mod arena;
pub mod config;
pub mod error;
pub mod ledger;
pub mod meter;
pub mod pool;
pub mod view;

pub use config::MemConfig;
pub use error::{MemError, MemResult, SessionAdmitError};
