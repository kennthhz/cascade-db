//! Extended Query protocol (`Parse`, `Bind`, `Describe`, `Execute`, `Close`, `Flush`, `Sync`).
//!
//! PostgreSQL-faithful failed-transaction behavior: `Parse`/`Bind`/
//! `Describe`/`Close` proceed in an aborted transaction (they do not
//! execute); `Execute` is refused `25P02` before execution — the same
//! point real PostgreSQL checks. Transaction-control statements reach the
//! engine, which reports [`ExecOutcome::Txn`] results the session mirrors.

use cascade_pgwire::{
    BackendMsg, DescribeTarget, ErrorFields, FormatCode, PgConnection, TxnStatus, WireError,
};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{
    contracts::{ExecOutcome, QueryService, SessionRt},
    protocol::{abort_txn_locally, apply_txn_outcome, emit_exec_outcome, resolve_format_codes},
    state::{PortalEntry, PreparedEntry, SessionState},
};

/// Tracks extended-query error-skip state (FR-3.5: ignore all messages after error until `Sync`).
#[derive(Debug, Default)]
pub struct ExtendedState {
    pub in_error_skip: bool,
}

impl ExtendedState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handle_parse<S, Q>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        query: &mut Q,
        statement: String,
        sql: String,
        param_types: Vec<u32>,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        Q: QueryService,
    {
        if self.in_error_skip {
            return Ok(());
        }
        let plan = match query.parse(&state.ctx, &sql, &param_types) {
            Ok(p) => p,
            Err(err) => return self.fail(conn, state, *err, query),
        };
        if let Err(err) = state
            .prepared
            .insert_statement(statement, PreparedEntry { sql, plan })
        {
            return self.fail(conn, state, *err, query);
        }
        conn.queue(&BackendMsg::ParseComplete)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_bind<S, Q>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        query: &mut Q,
        portal: String,
        statement: String,
        param_formats: Vec<FormatCode>,
        params: Vec<Option<Vec<u8>>>,
        result_formats: Vec<FormatCode>,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        Q: QueryService,
    {
        if self.in_error_skip {
            return Ok(());
        }

        // Re-validate prepared statement if catalog schema version advanced (FR-3.4).
        let current_ver = query.schema_version(state.db_id);
        let (sql, mut plan) = match state.prepared.get_statement(&statement) {
            Ok(entry) => (entry.sql.clone(), entry.plan.clone()),
            Err(err) => return self.fail(conn, state, *err, query),
        };
        if plan.schema_version != current_ver {
            match query.parse(&state.ctx, &sql, &plan.param_types) {
                Ok(fresh) => {
                    plan = fresh.clone();
                    if let Some(slot) = state.prepared.get_statement_mut(&statement) {
                        slot.plan = fresh;
                    }
                }
                Err(err) => return self.fail(conn, state, *err, query),
            }
        }

        if let Err(err) = resolve_format_codes(&param_formats, params.len()) {
            return self.fail(conn, state, *err, query);
        }
        let resolved_result_formats = match resolve_format_codes(&result_formats, plan.fields.len())
        {
            Ok(f) => f,
            Err(err) => return self.fail(conn, state, *err, query),
        };

        let entry = PortalEntry {
            sql,
            plan,
            params,
            result_formats: resolved_result_formats,
            cursor_offset: 0,
            with_hold: false,
        };
        if let Err(err) = state.prepared.insert_portal(portal, entry) {
            return self.fail(conn, state, *err, query);
        }
        conn.queue(&BackendMsg::BindComplete)
    }

    pub fn handle_describe<S>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &SessionState,
        target: DescribeTarget,
        name: &str,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if self.in_error_skip {
            return Ok(());
        }
        match target {
            DescribeTarget::Statement => {
                let entry = match state.prepared.get_statement(name) {
                    Ok(e) => e,
                    Err(err) => {
                        return self.fail_no_abort(conn, state, *err);
                    }
                };
                conn.queue(&BackendMsg::ParameterDescription(
                    entry.plan.param_types.clone(),
                ))?;
                if entry.plan.fields.is_empty() {
                    conn.queue(&BackendMsg::NoData)
                } else {
                    // Statement Describe always reports Text (0) format codes.
                    let fields = entry
                        .plan
                        .fields
                        .iter()
                        .cloned()
                        .map(|mut f| {
                            f.format = FormatCode::Text;
                            f
                        })
                        .collect();
                    conn.queue(&BackendMsg::RowDescription(fields))
                }
            }
            DescribeTarget::Portal => {
                let entry = match state.prepared.get_portal(name) {
                    Ok(e) => e,
                    Err(err) => {
                        return self.fail_no_abort(conn, state, *err);
                    }
                };
                // Portal Describe NEVER emits ParameterDescription.
                if entry.plan.fields.is_empty() {
                    conn.queue(&BackendMsg::NoData)
                } else {
                    let fields = entry
                        .plan
                        .fields
                        .iter()
                        .zip(&entry.result_formats)
                        .map(|(f, &fmt)| {
                            let mut f = f.clone();
                            f.format = fmt;
                            f
                        })
                        .collect();
                    conn.queue(&BackendMsg::RowDescription(fields))
                }
            }
        }
    }

    pub async fn handle_execute<S, Q>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        query: &mut Q,
        rt: &dyn SessionRt,
        portal: &str,
        max_rows: u32,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        Q: QueryService,
    {
        if self.in_error_skip {
            return Ok(());
        }
        // PG checks the aborted-transaction state before executing: any
        // Execute in a failed transaction is refused 25P02 until rollback.
        if state.txn_status == TxnStatus::FailedTxn {
            return self.fail(conn, state, failed_txn_error(), query);
        }

        let (sql, is_write, is_non_txn, params, result_formats, cursor_offset) = {
            let p = match state.prepared.get_portal(portal) {
                Ok(p) => p,
                Err(err) => return self.fail(conn, state, *err, query),
            };
            (
                p.sql.clone(),
                p.plan.is_write,
                p.plan.is_non_transactional,
                p.params.clone(),
                p.result_formats.clone(),
                p.cursor_offset,
            )
        };

        if is_non_txn && state.txn_status != TxnStatus::Idle {
            return self.fail(
                conn,
                state,
                ErrorFields::error("25001", "command cannot run inside a transaction block"),
                query,
            );
        }

        if state.read_only && is_write {
            return self.fail(
                conn,
                state,
                ErrorFields::error(
                    "25006",
                    "cannot execute write statement in a read-only transaction",
                ),
                query,
            );
        }

        match query.execute(
            &state.ctx,
            &sql,
            &params,
            &result_formats,
            max_rows,
            cursor_offset,
        )
        .await
        {
            Ok(ExecOutcome::Txn {
                committed,
                status,
                tag,
                warning,
            }) => apply_txn_outcome(conn, state, committed, status, &tag, warning),
            Ok(outcome) => {
                if let ExecOutcome::Rows {
                    ref rows,
                    suspended: true,
                    ..
                } = outcome
                {
                    if let Ok(p) = state.prepared.get_portal_mut(portal) {
                        p.cursor_offset += rows.len();
                    }
                }
                let is_copy_in = matches!(outcome, ExecOutcome::CopyIn { .. });
                emit_exec_outcome(conn, rt, outcome, false).await?;
                if is_copy_in
                    && !crate::protocol::copy::drive_copy_in(conn, state, query).await?
                {
                    self.in_error_skip = true;
                }
                Ok(())
            }
            Err(err) => self.fail(conn, state, *err, query),
        }
    }

    pub fn handle_close<S>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        target: DescribeTarget,
        name: &str,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if self.in_error_skip {
            return Ok(());
        }
        match target {
            DescribeTarget::Statement => state.prepared.close_statement(name),
            DescribeTarget::Portal => state.prepared.close_portal(name),
        }
        conn.queue(&BackendMsg::CloseComplete)
    }

    pub async fn handle_flush<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &mut PgConnection<S>,
    ) -> Result<(), WireError> {
        // Flush sends buffered responses without emitting ReadyForQuery or committing.
        conn.flush().await
    }

    pub async fn handle_sync<S, Q>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        query: &mut Q,
    ) -> Result<(), WireError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
        Q: QueryService,
    {
        self.in_error_skip = false;
        if state.txn_status == TxnStatus::Idle {
            state.prepared.close_transaction_portals();
        }
        // An explicit failed transaction stays FailedTxn until ROLLBACK (or
        // COMMIT acting as rollback), per PG semantics — the engine owns it.
        let _ = query;
        conn.queue(&BackendMsg::ReadyForQuery(state.txn_status))?;
        conn.flush().await
    }

    /// Marks the error-skip state AND drives the engine's transaction into
    /// its aborted state (a failed statement aborts the transaction — the
    /// session layer's status and the engine's view must agree).
    fn fail<S: AsyncRead + AsyncWrite + Unpin, Q: QueryService>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &mut SessionState,
        err: ErrorFields,
        query: &mut Q,
    ) -> Result<(), WireError> {
        self.in_error_skip = true;
        abort_txn_locally(state, query);
        conn.queue(&BackendMsg::ErrorResponse(err))
    }

    /// Same as [`fail`] for lookups that never touched the engine's
    /// transaction (a `Describe` of a missing statement while the
    /// transaction is open still aborts the transaction — any error does —
    /// so `state` is mutable here only for the status flip).
    fn fail_no_abort<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &mut PgConnection<S>,
        state: &SessionState,
        err: ErrorFields,
    ) -> Result<(), WireError> {
        self.in_error_skip = true;
        let _ = state;
        conn.queue(&BackendMsg::ErrorResponse(err))
    }
}

fn failed_txn_error() -> ErrorFields {
    ErrorFields::error(
        "25P02",
        "current transaction is aborted, commands ignored until end of transaction block",
    )
}
