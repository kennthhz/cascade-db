//! PostgreSQL 18 frontend (client → server) messages.

use crate::{PROTOCOL_3_0, PROTOCOL_3_2};

/// Supported PostgreSQL wire protocol versions.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    /// Protocol 3.0 (`196608`).
    V3_0,
    /// Protocol 3.2 (`196610`, PG 18 variable-length cancel keys).
    V3_2,
}

impl ProtocolVersion {
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::V3_0 => PROTOCOL_3_0,
            Self::V3_2 => PROTOCOL_3_2,
        }
    }

    pub const fn major(self) -> u16 {
        3
    }

    pub const fn minor(self) -> u16 {
        match self {
            Self::V3_0 => 0,
            Self::V3_2 => 2,
        }
    }
}

/// Wire format code for parameters and result columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatCode {
    Text = 0,
    Binary = 1,
}

impl FormatCode {
    pub fn from_i16(v: i16) -> Option<Self> {
        match v {
            0 => Some(Self::Text),
            1 => Some(Self::Binary),
            _ => None,
        }
    }
}

/// Target of a `Describe` (`'D'`) or `Close` (`'C'`) message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescribeTarget {
    Statement, // 'S'
    Portal,    // 'P'
}

impl DescribeTarget {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            b'S' => Some(Self::Statement),
            b'P' => Some(Self::Portal),
            _ => None,
        }
    }

    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Statement => b'S',
            Self::Portal => b'P',
        }
    }
}

/// Query cancellation key (3.0 fixed 32-bit vs PG 18 3.2 variable-length).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelKey {
    V3_0 { pid: i32, secret: i32 },
    V3_2 { key: Vec<u8> },
}

/// Parsed `StartupMessage` payload.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupMessage {
    pub major: u16,
    pub minor: u16,
    pub params: Vec<(String, String)>,
}

/// Startup-phase packet (no 1-byte type tag).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupPacket {
    SslRequest,
    GssEncRequest,
    CancelRequest(CancelKey),
    Startup(StartupMessage),
}

/// Regular-phase frontend message (1-byte tag + 4-byte length + payload).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontendMsg {
    Query(String),
    Parse {
        statement: String,
        query: String,
        param_types: Vec<u32>,
    },
    Bind {
        portal: String,
        statement: String,
        param_formats: Vec<FormatCode>,
        params: Vec<Option<Vec<u8>>>,
        result_formats: Vec<FormatCode>,
    },
    Describe {
        target: DescribeTarget,
        name: String,
    },
    Execute {
        portal: String,
        max_rows: u32,
    },
    Close {
        target: DescribeTarget,
        name: String,
    },
    Flush,
    Sync,
    Terminate,
    CopyData(Vec<u8>),
    CopyDone,
    CopyFail(String),
    /// Password / SASL response (`'p'`). Context (MD5/Cleartext/SASLInitial/SASLResponse)
    /// is interpreted by the auth driver.
    PasswordOrSasl(Vec<u8>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_constants() {
        assert_eq!(ProtocolVersion::V3_0.as_u32(), 196_608);
        assert_eq!(ProtocolVersion::V3_0.minor(), 0);
        assert_eq!(ProtocolVersion::V3_2.as_u32(), 196_610);
        assert_eq!(ProtocolVersion::V3_2.minor(), 2);
    }

    #[test]
    fn format_code_and_describe_target_conversions() {
        assert_eq!(FormatCode::from_i16(0), Some(FormatCode::Text));
        assert_eq!(FormatCode::from_i16(1), Some(FormatCode::Binary));
        assert_eq!(FormatCode::from_i16(2), None);

        assert_eq!(DescribeTarget::from_byte(b'S'), Some(DescribeTarget::Statement));
        assert_eq!(DescribeTarget::from_byte(b'P'), Some(DescribeTarget::Portal));
        assert_eq!(DescribeTarget::from_byte(b'X'), None);
    }

    #[test]
    fn cancel_key_variants() {
        let k30 = CancelKey::V3_0 { pid: 42, secret: 99 };
        let k32 = CancelKey::V3_2 { key: vec![1, 2, 3, 4, 5, 6] };
        assert_ne!(k30, k32);
    }
}
