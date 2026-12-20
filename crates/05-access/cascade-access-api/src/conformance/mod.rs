//! The conformance suite (access-api design §9, C11): written once, run
//! against every engine. Suites live in the group modules; this module
//! holds the harness trait and the report.

#![allow(dead_code)] // fixtures reserved for the heap-only S-group

mod groups;
mod suite;

pub use suite::{fixture_t, run_all, SuiteReport, TableHarness};
