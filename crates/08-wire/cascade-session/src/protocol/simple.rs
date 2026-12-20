//! Simple Query protocol (`'Q'`) handler (FR-3.1).
//!
//! ALL statements — transaction control included — go through the engine
//! (`QueryService::parse`/`execute`); the engine owns transaction semantics
//! (`25P01`/`25P02`, commit-as-rollback) and reports [`ExecOutcome::Txn`]
//! results, which the session mirrors for `ReadyForQuery`, portal
//! lifetimes, and the GUC stack. The session's own gates (`25001`
//! transaction-block guard, `25006` read-only) drive the engine's aborted
//! state through [`QueryService::txn_aborted`] so both views agree.

use cascade_pgwire::{BackendMsg, ErrorFields, PgConnection, TxnStatus, WireError};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    contracts::{ExecOutcome, QueryService, SessionRt},
    protocol::{abort_txn_locally, apply_txn_outcome, emit_exec_outcome, try_handle_session_reset},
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
    // Lexical split — naive ';' splitting would shred dollar quotes and
    // `E''` strings (the dollar-quoted-semicolon test's discriminator).
    let stmts = crate::split::split_statements(sql);
    let stmts: Vec<&str> = stmts.iter().map(String::as_str).collect();

    if stmts.is_empty() {
        conn.queue(&BackendMsg::EmptyQueryResponse)?;
        conn.queue(&BackendMsg::ReadyForQuery(state.txn_status))?;
        conn.flush().await?;
        return Ok(());
    }

    // NO implicit transaction wraps a multi-statement batch — the debug
    // engine's contract (and the pgmodel twin's): each statement executes
    // in the CURRENT transaction state; an error stops the batch, and an
    // explicit BEGIN earlier in the batch leaves FailedTxn for the client
    // to roll back, exactly like the old wire loop.
    for stmt in stmts {
        if try_handle_session_reset(conn, state, stmt)? {
            continue;
        }

        let plan = match query.parse(&state.ctx, stmt, &[]) {
            Ok(p) => p,
            Err(err) => {
                abort_txn_locally(state, query);
                conn.queue(&BackendMsg::ErrorResponse(*err))?;
                break;
            }
        };

        if plan.is_non_transactional && state.txn_status != TxnStatus::Idle {
            let err = ErrorFields::error("25001", "command cannot run inside a transaction block");
            abort_txn_locally(state, query);
            conn.queue(&BackendMsg::ErrorResponse(err))?;
            break;
        }

        if state.read_only && plan.is_write {
            let err = ErrorFields::error(
                "25006",
                "cannot execute write statement in a read-only transaction",
            );
            abort_txn_locally(state, query);
            conn.queue(&BackendMsg::ErrorResponse(err))?;
            break;
        }

        match query.execute(&state.ctx, stmt, &[], &[], 0, 0).await {
            Ok(ExecOutcome::Txn {
                committed,
                status,
                tag,
                warning,
            }) => {
                apply_txn_outcome(conn, state, committed, status, &tag, warning)?;
            }
            Ok(other) => {
                let is_copy_in = matches!(other, ExecOutcome::CopyIn { .. });
                emit_exec_outcome(conn, rt, other, true).await?;
                if is_copy_in {
                    crate::protocol::copy::drive_copy_in(conn, state, query).await?;
                }
            }
            Err(err) => {
                abort_txn_locally(state, query);
                conn.queue(&BackendMsg::ErrorResponse(*err))?;
                break;
            }
        }
    }

    conn.queue(&BackendMsg::ReadyForQuery(state.txn_status))?;
    conn.flush().await?;
    Ok(())
}
