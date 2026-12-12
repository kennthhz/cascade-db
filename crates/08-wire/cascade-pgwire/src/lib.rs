//! PostgreSQL 18 wire protocol (protocol 3.0 & 3.2).
//!
//! Pure, runtime-free, `!Send` codec and protocol state machine.
//! See `../AI/wire-requirements.md` and `../AI/wire-design.md`.

pub mod auth;
pub mod codec;
pub mod conn;
pub mod error;
pub mod msg;
pub mod startup;
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;
pub mod transport;

pub use auth::{Md5Auth, ScramServer, ScramVerifier};
pub use codec::{FrameDecoder, FrameEncoder, FrameLimits};
pub use conn::PgConnection;
pub use error::{ErrorFields, Severity, WireError, sqlstate};
pub use msg::{
    AuthRequest, BackendMsg, CancelKey, CopyFormat, DescribeTarget, FieldDesc, FormatCode,
    FrontendMsg, ProtocolVersion, StartupMessage, StartupPacket, TxnStatus,
};
pub use startup::{ParsedStartup, StartupConfig, StartupOutcome, read_startup};
pub use transport::{PgStream, TlsPolicy};

/// Protocol version 3.0 (`(3 << 16) | 0`).
pub const PROTOCOL_3_0: u32 = 196_608;
/// Protocol version 3.2 (`(3 << 16) | 2`, PostgreSQL 18 variable-length cancel keys).
pub const PROTOCOL_3_2: u32 = 196_610;
/// `SSLRequest` magic code (`(1234 << 16) | 5679`).
pub const SSL_REQUEST_CODE: u32 = 80_877_103;
/// `GSSENCRequest` magic code (`(1234 << 16) | 5680`).
pub const GSSENC_REQUEST_CODE: u32 = 80_877_104;
/// `CancelRequest` magic code (`(1234 << 16) | 5678`).
pub const CANCEL_REQUEST_CODE: u32 = 80_877_102;

/// Injected randomness (Architecture Rule 4) for SCRAM nonces, MD5 salts, and cancel secrets.
pub trait WireRng {
    fn fill_bytes(&mut self, dest: &mut [u8]);
}
