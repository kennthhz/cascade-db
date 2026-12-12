//! Deterministic test utilities: `SeededRng` and `FaultyStream`.

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use futures_lite::{AsyncRead, AsyncWrite};

use crate::WireRng;

/// Deterministic SplitMix64 PRNG for reproducible tests and simulation.
#[derive(Debug, Clone)]
pub struct SeededRng {
    state: u64,
}

impl SeededRng {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl WireRng for SeededRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

/// Injectable fault modes for `FaultyStream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultMode {
    None,
    /// Yields at most 1 byte per `poll_read`.
    ByteAtATime,
    /// Accepts at most `n` bytes per `poll_write`.
    WriteBackpressure(usize),
    /// Returns `Poll::Pending` forever after `n` read bytes.
    StallAfter(usize),
    /// Returns an I/O error after `n` read bytes.
    ErrorAfter(usize, io::ErrorKind),
}

/// In-memory `AsyncRead + AsyncWrite + Unpin` stream with injectable faults.
#[derive(Debug)]
pub struct FaultyStream {
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    read_count: usize,
    mode: FaultMode,
}

impl FaultyStream {
    pub fn new(incoming: impl Into<Vec<u8>>, mode: FaultMode) -> Self {
        Self {
            rx: VecDeque::from(incoming.into()),
            tx: Vec::new(),
            read_count: 0,
            mode,
        }
    }

    pub fn written(&self) -> &[u8] {
        &self.tx
    }
}

impl AsyncRead for FaultyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match self.mode {
            FaultMode::StallAfter(limit) if self.read_count >= limit => return Poll::Pending,
            FaultMode::ErrorAfter(limit, kind) if self.read_count >= limit => {
                return Poll::Ready(Err(io::Error::new(kind, "injected fault")));
            }
            _ => {}
        }
        if self.rx.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let max = match self.mode {
            FaultMode::ByteAtATime => 1,
            FaultMode::StallAfter(limit) | FaultMode::ErrorAfter(limit, _) => {
                (limit - self.read_count).min(buf.len())
            }
            _ => buf.len(),
        };
        let n = max.min(self.rx.len()).min(buf.len());
        for slot in &mut buf[..n] {
            *slot = self.rx.pop_front().unwrap();
        }
        self.read_count += n;
        Poll::Ready(Ok(n))
    }
}

impl AsyncWrite for FaultyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = match self.mode {
            FaultMode::WriteBackpressure(max) => buf.len().min(max.max(1)),
            _ => buf.len(),
        };
        self.tx.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::{AsyncReadExt, AsyncWriteExt, future::block_on};

    #[test]
    fn seeded_rng_is_deterministic() {
        let mut a = SeededRng::new(42);
        let mut b = SeededRng::new(42);
        let mut ba = [0u8; 16];
        let mut bb = [0u8; 16];
        a.fill_bytes(&mut ba);
        b.fill_bytes(&mut bb);
        assert_eq!(ba, bb);
    }

    #[test]
    fn faulty_stream_byte_at_a_time_and_error_injection() {
        block_on(async {
            let mut s = FaultyStream::new(b"hello".to_vec(), FaultMode::ByteAtATime);
            let mut buf = [0u8; 5];
            assert_eq!(s.read(&mut buf).await.unwrap(), 1);
            assert_eq!(buf[0], b'h');

            let mut s_err = FaultyStream::new(
                b"hello".to_vec(),
                FaultMode::ErrorAfter(2, io::ErrorKind::ConnectionReset),
            );
            let mut b2 = [0u8; 5];
            assert_eq!(s_err.read(&mut b2).await.unwrap(), 2);
            assert_eq!(
                s_err.read(&mut b2).await.unwrap_err().kind(),
                io::ErrorKind::ConnectionReset
            );

            let mut s_bp = FaultyStream::new(vec![], FaultMode::WriteBackpressure(2));
            assert_eq!(s_bp.write(b"abcd").await.unwrap(), 2);
            assert_eq!(s_bp.written(), b"ab");
        });
    }
}
