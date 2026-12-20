//! The in-memory fake engine (access-api design §8, C10): keeps every
//! promise of the contract. The executor's test double and the reference
//! model for real engines.

#![allow(dead_code)] // the suite driver (tests/conformance.rs) exercises the whole path

pub mod scan;
pub mod table;
pub mod table_impl;

pub use scan::FakeScan;
pub use table::{FakeConfig, FakeTable, LocatorFlavour};
pub use table_impl::FakeMaint;
