//! PostgreSQL authentication: SCRAM-SHA-256 / `-PLUS`, legacy MD5, and dummy SCRAM.

pub mod md5;
pub mod scram;

pub use md5::Md5Auth;
pub use scram::{ScramServer, ScramVerifier};
