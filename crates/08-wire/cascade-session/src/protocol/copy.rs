//! `COPY IN` (streaming + mid-stream error resync) and `COPY OUT` (FR-4.1–4.3).

use cascade_pgwire::{BackendMsg, ErrorFields, FrontendMsg, PgConnection, TxnStatus, WireError};
use futures_lite::{AsyncRead, AsyncWrite};

use crate::{contracts::QueryService, state::SessionState};

/// A failed `COPY IN` aborts the open transaction on BOTH views (session
/// status and the engine's aborted state), mirroring PG.
fn abort_txn<Q: QueryService>(state: &mut SessionState, query: &mut Q) {
    if state.txn_status == TxnStatus::InTxn {
        state.txn_status = TxnStatus::FailedTxn;
        query.txn_aborted(&state.ctx);
    }
}

/// Drives an active `COPY ... FROM STDIN` stream after `CopyInResponse` has been sent.
///
/// Returns `Ok(true)` if the copy completed cleanly, or `Ok(false)` if it failed and an
/// `ErrorResponse` was queued (after draining remaining `CopyData` until `CopyDone`/`CopyFail`).
pub async fn drive_copy_in<S, Q>(
    conn: &mut PgConnection<S>,
    state: &mut SessionState,
    query: &mut Q,
) -> Result<bool, WireError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    Q: QueryService,
{
    let mut failed = false;

    loop {
        let Some(msg) = conn.read_msg().await? else {
            query.copy_in_abort(&state.ctx);
            return Err(WireError::UnexpectedEof);
        };

        match msg {
            FrontendMsg::CopyData(data) => {
                if failed {
                    // Drain remaining CopyData until CopyDone/CopyFail.
                    continue;
                }
                if let Err(err) = query.copy_in_chunk(&state.ctx, &data).await {
                    query.copy_in_abort(&state.ctx);
                    abort_txn(state, query);
                    conn.queue(&BackendMsg::ErrorResponse(*err))?;
                    failed = true;
                }
            }
            FrontendMsg::CopyDone => {
                if failed {
                    return Ok(false);
                }
                match query.copy_in_finish(&state.ctx).await {
                    Ok(tag) => {
                        conn.queue(&BackendMsg::CommandComplete(tag))?;
                        return Ok(true);
                    }
                    Err(err) => {
                        abort_txn(state, query);
                        conn.queue(&BackendMsg::ErrorResponse(*err))?;
                        return Ok(false);
                    }
                }
            }
            FrontendMsg::CopyFail(reason) => {
                if !failed {
                    query.copy_in_abort(&state.ctx);
                    abort_txn(state, query);
                    conn.queue(&BackendMsg::ErrorResponse(ErrorFields::error(
                        "57014",
                        format!("COPY from stdin failed: {reason}"),
                    )))?;
                }
                return Ok(false);
            }
            _ => {
                query.copy_in_abort(&state.ctx);
                return Err(WireError::protocol("unexpected message during COPY IN"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::DatabaseId,
        testutil::FakeQueryService,
    };
    use cascade_pgwire::{
        FrameLimits, PgStream,
        testutil::{FaultMode, FaultyStream},
    };
    use futures_lite::future::block_on;

    fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(tag);
        out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn copy_in_zero_rows_and_mid_stream_error_drains_cleanly() {
        block_on(async {
            // 0-row COPY IN -> COPY 0
            let input = frame(b'c', &[]);
            let mut conn = PgConnection::new(
                PgStream::plain(FaultyStream::new(input, FaultMode::None)),
                vec![],
                FrameLimits::default(),
            );
            let mut state = SessionState::new(DatabaseId(1), "u".into(), false, &[]);
            let mut qs = FakeQueryService::default();
            drive_copy_in(&mut conn, &mut state, &mut qs).await.unwrap();
            conn.flush().await.unwrap();
            let (raw, _, _) = conn.into_inner().into_parts();
            assert!(raw.written().windows(6).any(|w| w == b"COPY 0"));

            // Mid-stream error after 1 chunk drains 2nd chunk until CopyDone
            let mut input2 = frame(b'd', b"row1\n");
            input2.extend(frame(b'd', b"bad_row2\n"));
            input2.extend(frame(b'd', b"trailing_row3\n"));
            input2.extend(frame(b'c', &[]));
            let mut conn2 = PgConnection::new(
                PgStream::plain(FaultyStream::new(input2, FaultMode::None)),
                vec![],
                FrameLimits::default(),
            );
            let mut qs2 = FakeQueryService {
                fail_copy_in_after: Some(1),
                ..Default::default()
            };
            drive_copy_in(&mut conn2, &mut state, &mut qs2).await.unwrap();
            conn2.flush().await.unwrap();
            assert!(qs2.copy_in_chunks.is_empty()); // aborted
            let (raw2, _, _) = conn2.into_inner().into_parts();
            assert_eq!(raw2.written()[0], b'E');

            // Unexpected non-Copy message during COPY IN -> 08P01
            let bad = frame(b'Q', b"SELECT 1\0");
            let mut conn3 = PgConnection::new(
                PgStream::plain(FaultyStream::new(bad, FaultMode::None)),
                vec![],
                FrameLimits::default(),
            );
            assert_eq!(
                drive_copy_in(&mut conn3, &mut state, &mut qs)
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "08P01"
            );
        });
    }
}
