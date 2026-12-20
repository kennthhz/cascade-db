//! Simple Query, Extended Query, and COPY protocol handlers.

pub mod copy;
pub mod extended;
pub mod simple;

use cascade_pgwire::{BackendMsg, ErrorFields, FormatCode, PgConnection, Severity, TxnStatus, WireError};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    contracts::{ExecOutcome, QueryService, SessionResult, SessionRt},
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
        // Transaction outcomes are emitted by `apply_txn_outcome` (which
        // also mirrors session state) — never through this path.
        ExecOutcome::Txn { tag, warning, .. } => {
            if let Some((code, message)) = warning {
                conn.queue(&BackendMsg::NoticeResponse(warning_fields(code, message)))?;
            }
            conn.queue(&BackendMsg::CommandComplete(tag))?;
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

/// Mirrors an engine-reported transaction outcome into session state: the new
/// status, non-`WITH HOLD` portal cleanup when the transaction ends, and the
/// GUC stack's commit/rollback diffs (emitted as `ParameterStatus`).
/// The session layer refused a statement by its own rules while a
/// transaction was open: the session's status enters `FailedTxn` AND the
/// engine's transaction enters its aborted state, so a later `COMMIT`
/// (as-rollback) or `ROLLBACK` lands on a consistent engine view.
pub fn abort_txn_locally<Q: QueryService>(
    state: &mut SessionState,
    query: &mut Q,
) {
    if state.txn_status == TxnStatus::InTxn {
        state.txn_status = TxnStatus::FailedTxn;
        query.txn_aborted(&state.ctx);
    }
}

pub fn apply_txn_outcome<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    state: &mut SessionState,
    committed: bool,
    status: TxnStatus,
    tag: &str,
    warning: Option<(String, String)>,
) -> Result<(), WireError> {
    // PG's transaction-control warnings ride a SUCCESSFUL command:
    // NoticeResponse (severity WARNING) before the CommandComplete.
    if let Some((code, message)) = warning {
        conn.queue(&BackendMsg::NoticeResponse(warning_fields(code, message)))?;
    }
    let diffs = match (state.txn_status, status, committed) {
        // A transaction actually ended: drive the GUC stack by HOW it ended.
        (_, TxnStatus::Idle, true) => state.gucs.on_commit(),
        (_, TxnStatus::Idle, false) => state.gucs.on_rollback(),
        _ => Vec::new(),
    };
    emit_guc_diffs(conn, diffs)?;
    if status == TxnStatus::Idle && state.txn_status != TxnStatus::Idle {
        state.prepared.close_transaction_portals();
    }
    state.txn_status = status;
    conn.queue(&BackendMsg::CommandComplete(tag.to_owned()))
}

/// A WARNING-severity NoticeResponse — PG's transaction-control warnings
/// (25P01/25001) are warnings, not notices; the severity string is what
/// libpq/psql renders.
fn warning_fields(code: String, message: String) -> ErrorFields {
    let mut f = ErrorFields::error(code, message);
    f.severity = Severity::Warning;
    f
}

/// Handles session-level commands (`DISCARD ALL`, `RESET ALL`, `DEALLOCATE ALL`) if matched.
/// PG-faithful: `DISCARD ALL` cannot run inside a transaction block (`25001`).
pub fn try_handle_session_reset<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut PgConnection<S>,
    state: &mut SessionState,
    sql: &str,
) -> Result<bool, WireError> {
    let trimmed = sql.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    if trimmed == "DISCARD ALL" && state.txn_status != TxnStatus::Idle {
        conn.queue(&BackendMsg::ErrorResponse(ErrorFields::error(
            "25001",
            "DISCARD ALL cannot run inside a transaction block",
        )))?;
        return Ok(true);
    }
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
