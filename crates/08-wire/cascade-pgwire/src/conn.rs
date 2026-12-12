//! `!Send`, strictly cancel-safe PostgreSQL wire connection driver.

use std::{collections::VecDeque, marker::PhantomData, rc::Rc};

use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    codec::{FrameDecoder, FrameEncoder, FrameLimits},
    error::{ErrorFields, WireError},
    msg::{BackendMsg, FrontendMsg},
    transport::PgStream,
};

/// High-level `!Send` PostgreSQL wire connection over any `AsyncRead + AsyncWrite`.
pub struct PgConnection<S> {
    stream: PgStream<S>,
    decoder: FrameDecoder,
    encoder: FrameEncoder,
    async_queue: VecDeque<BackendMsg>,
    _not_send: PhantomData<Rc<()>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> PgConnection<S> {
    pub fn new(stream: PgStream<S>, leftover: Vec<u8>, limits: FrameLimits) -> Self {
        Self {
            stream,
            decoder: FrameDecoder::with_leftover(leftover, limits),
            encoder: FrameEncoder::new(limits),
            async_queue: VecDeque::new(),
            _not_send: PhantomData,
        }
    }

    pub fn stream(&self) -> &PgStream<S> {
        &self.stream
    }

    /// Reads the next frontend message. Returns `Ok(None)` on clean EOF.
    ///
    /// **Strictly cancel-safe**: all partial bytes accumulate inside `self.decoder`,
    /// so dropping this future mid-frame (e.g. in `select!`) never loses bytes.
    pub async fn read_msg(&mut self) -> Result<Option<FrontendMsg>, WireError> {
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(msg) = self.decoder.try_decode_msg()? {
                return Ok(Some(msg));
            }
            let n = self.stream.read(&mut tmp).await?;
            if n == 0 {
                return if self.decoder.is_empty() {
                    Ok(None)
                } else {
                    Err(WireError::UnexpectedEof)
                };
            }
            self.decoder.push_bytes(&tmp[..n]);
        }
    }

    /// Queues a backend message into the coalescing write buffer.
    pub fn queue(&mut self, msg: &BackendMsg) -> Result<(), WireError> {
        self.encoder.encode(msg)
    }

    /// Returns true if the write buffer has reached `write_high_water`.
    pub fn should_flush(&self) -> bool {
        self.encoder.should_flush()
    }

    /// Flushes all queued backend messages to the underlying stream.
    pub async fn flush(&mut self) -> Result<(), WireError> {
        if !self.encoder.as_bytes().is_empty() {
            self.stream.write_all_and_flush(self.encoder.as_bytes()).await?;
            self.encoder.clear();
        }
        Ok(())
    }

    /// Shrinks idle read/write buffers back to `initial_buf_cap` (50k-connection memory budget).
    pub fn shrink_idle_buffers(&mut self) {
        self.decoder.shrink_idle_buffers();
        self.encoder.shrink_idle_buffers();
    }

    /// Sends a `FATAL` `ErrorResponse` and closes the stream — never emits `ReadyForQuery`.
    pub async fn send_fatal_and_close(&mut self, err: &ErrorFields) -> Result<(), WireError> {
        self.encoder.clear();
        self.encoder.encode(&BackendMsg::ErrorResponse(err.clone()))?;
        self.flush().await?;
        self.stream.close().await?;
        Ok(())
    }

    /// Enqueues an asynchronous message (`NotificationResponse`, `NoticeResponse`, `ParameterStatus`)
    /// to be flushed at the next safe message boundary.
    pub fn enqueue_async(&mut self, msg: BackendMsg) {
        self.async_queue.push_back(msg);
    }

    /// Flushes all pending async messages at a complete message boundary.
    pub async fn flush_async_if_idle(&mut self) -> Result<(), WireError> {
        while let Some(msg) = self.async_queue.pop_front() {
            self.encoder.encode(&msg)?;
        }
        self.flush().await
    }

    pub fn into_inner(self) -> PgStream<S> {
        self.stream
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        error::sqlstate,
        testutil::{FaultMode, FaultyStream},
    };
    use futures_lite::future::block_on;
    use static_assertions::assert_not_impl_any;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    assert_not_impl_any!(PgConnection<FaultyStream>: Send, Sync);

    #[test]
    fn read_msg_is_cancel_safe_across_async_notification_flush() {
        // Stream stalls after 3 bytes -> read_msg returns Pending -> drop future ->
        // flush async NotificationResponse -> feed remaining bytes -> resume with zero loss!
        let mut full = vec![b'Q', 0, 0, 0, 13];
        full.extend_from_slice(b"SELECT 1\0");
        let stream = PgStream::plain(FaultyStream::new(full.clone(), FaultMode::StallAfter(3)));
        let mut conn = PgConnection::new(stream, Vec::new(), FrameLimits::default());
        {
            let mut fut = Box::pin(conn.read_msg());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        } // future dropped mid-frame after 3 bytes!

        // Flush an async NotificationResponse at the safe boundary
        conn.enqueue_async(BackendMsg::NotificationResponse {
            pid: 1,
            channel: "ch".into(),
            payload: "hi".into(),
        });
        block_on(conn.flush_async_if_idle()).unwrap();

        // Feed remaining bytes into decoder and resume read_msg -> zero bytes lost!
        conn.decoder.push_bytes(&full[3..]);
        let msg = block_on(conn.read_msg()).unwrap();
        assert_eq!(msg, Some(FrontendMsg::Query("SELECT 1".into())));

        let (raw_s, _, _) = conn.into_inner().into_parts();
        assert_eq!(raw_s.written()[0], b'A'); // NotificationResponse was flushed cleanly
    }

    #[test]
    fn send_fatal_emits_error_without_ready_for_query() {
        block_on(async {
            let stream = PgStream::plain(FaultyStream::new(vec![], FaultMode::None));
            let mut conn = PgConnection::new(stream, Vec::new(), FrameLimits::default());
            let fatal = ErrorFields::fatal(sqlstate::ADMIN_SHUTDOWN, "shutting down");
            conn.send_fatal_and_close(&fatal).await.unwrap();

            let (raw_s, _, _) = conn.into_inner().into_parts();
            assert_eq!(raw_s.written()[0], b'E');
            // Must NOT contain a trailing ReadyForQuery ('Z')
            assert!(!raw_s.written().ends_with(&[b'Z', 0, 0, 0, 5, b'I']));
        });
    }

    #[test]
    fn truncated_frame_at_eof_returns_unexpected_eof() {
        block_on(async {
            // Only 3 bytes of a Query frame, then EOF
            let stream = PgStream::plain(FaultyStream::new(vec![b'Q', 0, 0], FaultMode::None));
            let mut conn = PgConnection::new(stream, Vec::new(), FrameLimits::default());
            assert!(matches!(conn.read_msg().await, Err(WireError::UnexpectedEof)));

            // Clean EOF at frame boundary still returns Ok(None)
            let stream = PgStream::plain(FaultyStream::new(vec![], FaultMode::None));
            let mut conn = PgConnection::new(stream, Vec::new(), FrameLimits::default());
            assert_eq!(conn.read_msg().await.unwrap(), None);
        });
    }
}
