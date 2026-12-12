//! Simple Query protocol (`'Q'`) handler (FR-3.1).

use cascade_pgwire::{BackendMsg, ErrorFields, PgConnection, TxnStatus, WireError};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    contracts::{QueryService, SessionRt},
    protocol::{emit_exec_outcome, emit_guc_diffs, try_handle_session_reset},
    state::SessionState,
};

/// Executes a Simple Query (`'Q'`) string (possibly multi-statement) and emits `ReadyForQuery`.
pub async fn handle_simple_query<S, Q>(
    conn: &mut PgConnection<S>,
    state: &mut SessionState,
    query: &mut Q,
    rt: &dyn SessionRt,
    sql: &str,
) -> Result<(), WireError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    Q: QueryService,
{
    let stmts: Vec<&str> = sql
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    if stmts.is_empty() {
        conn.queue(&BackendMsg::EmptyQueryResponse)?;
        conn.queue(&BackendMsg::ReadyForQuery(state.txn_status))?;
        conn.flush().await?;
        return Ok(());
    }

    let multi_stmt = stmts.len() > 1;
    let started_implicit = multi_stmt && state.txn_status == TxnStatus::Idle;

    for stmt in stmts {
        let upper = stmt.to_ascii_uppercase();

        // Failed transaction block: only ROLLBACK is allowed (`25P02`).
        if state.txn_status == TxnStatus::FailedTxn && !upper.starts_with("ROLLBACK") {
            let err = ErrorFields::error(
                "25P02",
                "current transaction is aborted, commands ignored until end of transaction block",
            );
            conn.queue(&BackendMsg::ErrorResponse(err))?;
            break;
        }

        if upper == "BEGIN" || upper == "START TRANSACTION" {
            if state.txn_status == TxnStatus::Idle {
                if let Err(err) = query.begin_txn(&state.ctx) {
                    conn.queue(&BackendMsg::ErrorResponse(*err))?;
                    break;
                }
                state.txn_status = TxnStatus::InTxn;
            }
            conn.queue(&BackendMsg::CommandComplete("BEGIN".into()))?;
            continue;
        }
        if upper == "COMMIT" || upper == "END" {
            if state.txn_status == TxnStatus::InTxn {
                if let Err(err) = query.commit_txn(&state.ctx) {
                    state.txn_status = TxnStatus::FailedTxn;
                    conn.queue(&BackendMsg::ErrorResponse(*err))?;
                    break;
                }
                let diffs = state.gucs.on_commit();
                emit_guc_diffs(conn, diffs)?;
                state.prepared.close_transaction_portals();
                state.txn_status = TxnStatus::Idle;
                conn.queue(&BackendMsg::CommandComplete("COMMIT".into()))?;
            } else if state.txn_status == TxnStatus::FailedTxn {
                query.rollback_txn(&state.ctx);
                let diffs = state.gucs.on_rollback();
                emit_guc_diffs(conn, diffs)?;
                state.prepared.close_transaction_portals();
                state.txn_status = TxnStatus::Idle;
                conn.queue(&BackendMsg::CommandComplete("ROLLBACK".into()))?;
            } else {
                conn.queue(&BackendMsg::CommandComplete("COMMIT".into()))?;
            }
            continue;
        }
        if upper.starts_with("ROLLBACK") {
            query.rollback_txn(&state.ctx);
            let diffs = state.gucs.on_rollback();
            emit_guc_diffs(conn, diffs)?;
            state.prepared.close_transaction_portals();
            state.txn_status = TxnStatus::Idle;
            conn.queue(&BackendMsg::CommandComplete("ROLLBACK".into()))?;
            continue;
        }

        if try_handle_session_reset(conn, state, stmt)? {
            continue;
        }

        let plan = match query.parse(&state.ctx, stmt, &[]) {
            Ok(p) => p,
            Err(err) => {
                if state.txn_status == TxnStatus::InTxn {
                    state.txn_status = TxnStatus::FailedTxn;
                }
                conn.queue(&BackendMsg::ErrorResponse(*err))?;
                break;
            }
        };

        if plan.is_non_transactional && (state.txn_status != TxnStatus::Idle || multi_stmt) {
            let err = ErrorFields::error(
                "25001",
                "command cannot run inside a transaction block",
            );
            if state.txn_status == TxnStatus::InTxn {
                state.txn_status = TxnStatus::FailedTxn;
            }
            conn.queue(&BackendMsg::ErrorResponse(err))?;
            break;
        }

        if state.read_only && plan.is_write {
            let err = ErrorFields::error(
                "25006",
                "cannot execute write statement in a read-only transaction",
            );
            if state.txn_status == TxnStatus::InTxn {
                state.txn_status = TxnStatus::FailedTxn;
            }
            conn.queue(&BackendMsg::ErrorResponse(err))?;
            break;
        }

        match query.execute(&state.ctx, stmt, &[], &[], 0, 0) {
            Ok(outcome) => {
                let is_copy_in = matches!(outcome, crate::contracts::ExecOutcome::CopyIn { .. });
                emit_exec_outcome(conn, rt, outcome, true).await?;
                if is_copy_in {
                    crate::protocol::copy::drive_copy_in(conn, state, query).await?;
                }
            }
            Err(err) => {
                if state.txn_status == TxnStatus::InTxn {
                    state.txn_status = TxnStatus::FailedTxn;
                }
                conn.queue(&BackendMsg::ErrorResponse(*err))?;
                break;
            }
        }
    }

    if started_implicit && state.txn_status == TxnStatus::FailedTxn {
        query.rollback_txn(&state.ctx);
        state.txn_status = TxnStatus::Idle;
    }

    conn.queue(&BackendMsg::ReadyForQuery(state.txn_status))?;
    conn.flush().await?;
    Ok(())
}
