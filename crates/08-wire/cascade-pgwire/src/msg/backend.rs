//! PostgreSQL 18 backend (server → client) messages.

use crate::{
    error::ErrorFields,
    msg::frontend::{CancelKey, FormatCode},
};

/// Transaction status byte carried in `ReadyForQuery` (`'Z'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus {
    Idle,      // b'I'
    InTxn,     // b'T'
    FailedTxn, // b'E'
}

impl TxnStatus {
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Idle => b'I',
            Self::InTxn => b'T',
            Self::FailedTxn => b'E',
        }
    }
}

/// Overall COPY format byte (`0` = text/CSV, `1` = binary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyFormat {
    Text = 0,
    Binary = 1,
}

/// 6-field PG `RowDescription` column metadata (FR-3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDesc {
    pub name: String,
    pub table_oid: u32,
    pub column_attnum: i16,
    pub type_oid: u32,
    pub type_size: i16,
    pub type_mod: i32,
    pub format: FormatCode,
}

/// Authentication challenge / status (`'R'`).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRequest {
    Ok,
    CleartextPassword,
    Md5Password([u8; 4]),
    Sasl(Vec<String>),
    SaslContinue(Vec<u8>),
    SaslFinal(Vec<u8>),
}

/// Backend message (server → client).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendMsg {
    Authentication(AuthRequest),
    NegotiateProtocolVersion {
        newest_minor: u32,
        unrecognized_options: Vec<String>,
    },
    ParameterStatus {
        name: String,
        value: String,
    },
    BackendKeyData(CancelKey),
    ReadyForQuery(TxnStatus),
    ParseComplete,
    BindComplete,
    CloseComplete,
    NoData,
    EmptyQueryResponse,
    ParameterDescription(Vec<u32>),
    RowDescription(Vec<FieldDesc>),
    DataRow(Vec<Option<Vec<u8>>>),
    CommandComplete(String),
    PortalSuspended,
    CopyInResponse {
        format: CopyFormat,
        column_formats: Vec<FormatCode>,
    },
    CopyOutResponse {
        format: CopyFormat,
        column_formats: Vec<FormatCode>,
    },
    CopyData(Vec<u8>),
    CopyDone,
    ErrorResponse(ErrorFields),
    NoticeResponse(ErrorFields),
    NotificationResponse {
        pid: i32,
        channel: String,
        payload: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txn_status_bytes() {
        assert_eq!(TxnStatus::Idle.as_byte(), b'I');
        assert_eq!(TxnStatus::InTxn.as_byte(), b'T');
        assert_eq!(TxnStatus::FailedTxn.as_byte(), b'E');
    }

    #[test]
    fn field_desc_holds_all_six_metadata_fields() {
        let f = FieldDesc {
            name: "price".into(),
            table_oid: 16384,
            column_attnum: 2,
            type_oid: 1700,
            type_size: -1,
            type_mod: 655366,
            format: FormatCode::Text,
        };
        assert_eq!(f.table_oid, 16384);
        assert_eq!(f.column_attnum, 2);
        assert_eq!(f.type_oid, 1700);
        assert_eq!(f.type_size, -1);
        assert_eq!(f.type_mod, 655366);
        assert_eq!(f.format, FormatCode::Text);
    }
}
