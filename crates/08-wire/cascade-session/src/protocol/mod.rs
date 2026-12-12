//! Simple Query, Extended Query, and COPY protocol handlers.

pub mod copy;
pub mod extended;
pub mod simple;

use cascade_pgwire::{BackendMsg, ErrorFields, FormatCode, PgConnection, WireError};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    contracts::{ExecOutcome, SessionResult, SessionRt},
    state::SessionState,
};

/// Resolves PostgreSQL Bind format-code rules:
/// `0` -> all Text; `1` -> broadcast to `count`; `count` -> 1-to-1; else `08P01`.
pub fn resolve_format_codes(codes: &[FormatCode], count: usize) -> SessionResult<Vec<FormatCode>> {
    match codes.len() {
        0 => Ok(vec![FormatCode::Text; count]),
        1 => Ok(vec![codes[0]; count]),
        n if n == count => Ok(codes.to_vec()),
        _ => Err(Box::new(ErrorFields::error(
            "08P01",
            format!("format code count {} does not match {}", codes.len(), count),
        ))),
    }
}

/// Streams an `ExecOutcome` onto `conn`, recording the `serialize` phase and respecting
/// `should_flush()` backpressure and `rt.should_yield()`.
pub async fn emit_exec_outcome<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    rt: &dyn SessionRt,
    outcome: ExecOutcome,
    emit_row_desc: bool,
) -> Result<(), WireError> {
    rt.record_phase("serialize");
    match outcome {
        ExecOutcome::Rows {
            fields,
            rows,
            suspended,
            tag,
        } => {
            if emit_row_desc {
                conn.queue(&BackendMsg::RowDescription(fields))?;
            }
            for row in rows {
                conn.queue(&BackendMsg::DataRow(row))?;
                if conn.should_flush() || rt.should_yield() {
                    conn.flush().await?;
                }
            }
            if suspended {
                conn.queue(&BackendMsg::PortalSuspended)?;
            } else {
                conn.queue(&BackendMsg::CommandComplete(tag))?;
            }
        }
        ExecOutcome::Command(tag) => {
            conn.queue(&BackendMsg::CommandComplete(tag))?;
        }
        ExecOutcome::CopyIn {
            format,
            column_formats,
        } => {
            conn.queue(&BackendMsg::CopyInResponse {
                format,
                column_formats,
            })?;
            conn.flush().await?;
        }
        ExecOutcome::CopyOut {
            format,
            column_formats,
            chunks,
            tag,
        } => {
            conn.queue(&BackendMsg::CopyOutResponse {
                format,
                column_formats,
            })?;
            for chunk in chunks {
                conn.queue(&BackendMsg::CopyData(chunk))?;
                if conn.should_flush() || rt.should_yield() {
                    conn.flush().await?;
                }
            }
            conn.queue(&BackendMsg::CopyDone)?;
            conn.queue(&BackendMsg::CommandComplete(tag))?;
        }
    }
    Ok(())
}

/// Emits `ParameterStatus` messages for any GUC diffs produced by commit/rollback/discard.
pub fn emit_guc_diffs<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    diffs: Vec<(String, String)>,
) -> Result<(), WireError> {
    for (name, value) in diffs {
        conn.queue(&BackendMsg::ParameterStatus { name, value })?;
    }
    Ok(())
}

/// Handles session-level commands (`DISCARD ALL`, `RESET ALL`, `DEALLOCATE ALL`) if matched.
pub fn try_handle_session_reset<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    state: &mut SessionState,
    sql: &str,
) -> Result<bool, WireError> {
    let trimmed = sql.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    match trimmed.as_str() {
        "DISCARD ALL" => {
            let diffs = state.discard_all();
            emit_guc_diffs(conn, diffs)?;
            conn.queue(&BackendMsg::CommandComplete("DISCARD ALL".into()))?;
            Ok(true)
        }
        "RESET ALL" => {
            let diffs = state.gucs.reset_all();
            emit_guc_diffs(conn, diffs)?;
            conn.queue(&BackendMsg::CommandComplete("RESET".into()))?;
            Ok(true)
        }
        "DEALLOCATE ALL" => {
            state.prepared.deallocate_all();
            conn.queue(&BackendMsg::CommandComplete("DEALLOCATE ALL".into()))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}
