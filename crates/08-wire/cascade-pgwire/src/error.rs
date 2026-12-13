//! Wire-protocol errors and PostgreSQL `ErrorResponse` / `NoticeResponse` fields.

use std::io;
use thiserror::Error;

/// Standard PostgreSQL SQLSTATE codes used at the wire layer.
pub mod sqlstate {
    pub const PROTOCOL_VIOLATION: &str = "08P01";
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    pub const CHARACTER_NOT_IN_REPERTOIRE: &str = "22021";
    pub const INVALID_AUTHORIZATION_SPECIFICATION: &str = "28000";
    pub const INVALID_PASSWORD: &str = "28P01";
    pub const INVALID_CATALOG_NAME: &str = "3D000";
    pub const TOO_MANY_CONNECTIONS: &str = "53300";
    pub const QUERY_CANCELED: &str = "57014";
    pub const ADMIN_SHUTDOWN: &str = "57P01";
    pub const CANNOT_CONNECT_NOW: &str = "57P03";
}

/// Severity of a PostgreSQL `ErrorResponse` or `NoticeResponse`.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Fatal,
    Panic,
    Warning,
    Notice,
    Info,
    Debug,
    Log,
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
            Self::Panic => "PANIC",
            Self::Warning => "WARNING",
            Self::Notice => "NOTICE",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Log => "LOG",
        }
    }

    pub const fn is_fatal(self) -> bool {
        matches!(self, Self::Fatal | Self::Panic)
    }
}

/// Structured fields for PostgreSQL `ErrorResponse` (`'E'`) and `NoticeResponse` (`'N'`).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFields {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub position: Option<u32>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column: Option<String>,
    pub constraint: Option<String>,
}

impl ErrorFields {
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code: code.into(),
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            schema: None,
            table: None,
            column: None,
            constraint: None,
        }
    }

    pub fn fatal(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Fatal,
            ..Self::error(code, message)
        }
    }

    pub fn notice(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Notice,
            ..Self::error(code, message)
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_position(mut self, pos: u32) -> Self {
        self.position = Some(pos);
        self
    }
}

/// Wire-layer error type.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum WireError {
    #[error("protocol violation ({code}): {message}")]
    ProtocolViolation { code: &'static str, message: String },

    #[error("feature not supported: {0}")]
    UnsupportedFeature(String),

    #[error("invalid UTF-8 in wire string: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),

    #[error("protocol violation: frame length {len} exceeds maximum {max}")]
    FrameTooLarge { len: usize, max: usize },

    #[error("unexpected EOF")]
    UnexpectedEof,

    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

impl WireError {
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::ProtocolViolation {
            code: sqlstate::PROTOCOL_VIOLATION,
            message: message.into(),
        }
    }

    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::ProtocolViolation { code, .. } => code,
            Self::UnsupportedFeature(_) => sqlstate::FEATURE_NOT_SUPPORTED,
            Self::InvalidUtf8(_) => sqlstate::CHARACTER_NOT_IN_REPERTOIRE,
            Self::FrameTooLarge { .. } => sqlstate::PROTOCOL_VIOLATION,
            Self::UnexpectedEof | Self::Io(_) => sqlstate::PROTOCOL_VIOLATION,
        }
    }

    pub fn to_fatal_fields(&self) -> ErrorFields {
        ErrorFields::fatal(self.sqlstate(), self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_fields_severity_and_optional_builders() {
        let err = ErrorFields::error(sqlstate::PROTOCOL_VIOLATION, "bad frame")
            .with_detail("length < 4")
            .with_hint("check client framing")
            .with_position(12);
        assert_eq!(err.severity, Severity::Error);
        assert!(!err.severity.is_fatal());
        assert_eq!(err.code, "08P01");
        assert_eq!(err.detail.as_deref(), Some("length < 4"));
        assert_eq!(err.hint.as_deref(), Some("check client framing"));
        assert_eq!(err.position, Some(12));

        let fatal = ErrorFields::fatal(sqlstate::ADMIN_SHUTDOWN, "shutting down");
        assert!(fatal.severity.is_fatal());
        assert_eq!(fatal.severity.as_str(), "FATAL");
        assert_eq!(fatal.code, "57P01");
    }

    #[test]
    fn wire_error_maps_to_expected_sqlstates() {
        assert_eq!(WireError::protocol("bad").sqlstate(), "08P01");
        assert_eq!(
            WireError::UnsupportedFeature("FunctionCall".into()).sqlstate(),
            "0A000"
        );
        assert_eq!(
            WireError::FrameTooLarge { len: 100, max: 64 }.sqlstate(),
            "08P01"
        );
        #[allow(invalid_from_utf8)]
        let bad_utf8 = std::str::from_utf8(&[0xff]).unwrap_err();
        assert_eq!(WireError::from(bad_utf8).sqlstate(), "22021");
    }
}
