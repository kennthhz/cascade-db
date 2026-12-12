//! Whole-session proxy for read-write sessions landing on a non-leader node (managed service, FR-5.2).

use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use cascade_pgwire::{ParsedStartup, WireError};

use crate::contracts::DatabaseId;

/// Metadata forwarded from the edge node to the leader node when opening a proxied session.
#[derive(Debug, Clone)]
pub struct ProxyHeader {
    pub db_id: DatabaseId,
    pub channel_binding: Option<[u8; 32]>,
    pub startup: ParsedStartup,
    pub leftover: Vec<u8>,
}

/// Copies a chunk of bytes from `src` to `dst` (used by bidirectional proxy tasks).
pub async fn forward_one_way<R, W>(mut src: R, mut dst: W) -> Result<u64, WireError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            dst.flush().await?;
            return Ok(total);
        }
        dst.write_all(&buf[..n]).await?;
        dst.flush().await?;
        total += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cascade_pgwire::testutil::{FaultMode, FaultyStream};
    use futures_lite::future::block_on;

    #[test]
    fn proxy_forwards_bytes_and_closes_cleanly_on_eof() {
        block_on(async {
            let src = FaultyStream::new(b"pg-wire-bytes".to_vec(), FaultMode::ByteAtATime);
            let mut dst = FaultyStream::new(vec![], FaultMode::WriteBackpressure(3));
            let n = forward_one_way(src, &mut dst).await.unwrap();
            assert_eq!(n, 13);
            assert_eq!(dst.written(), b"pg-wire-bytes");
        });
    }
}
