//! Async `PgStream<S>` with pure-Rust `rustls` TLS 1.2/1.3 upgrade and
//! `tls-server-end-point` channel-binding token extraction.

use std::{
    io::{self, Read, Write},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures_lite::{AsyncRead, AsyncWrite, AsyncWriteExt};
use sha2::{Digest, Sha256};

use crate::error::WireError;

/// Server TLS policy for incoming client connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsPolicy {
    /// Reply `'N'` to `SSLRequest` and accept plaintext.
    Disabled,
    /// Reply `'S'` to `SSLRequest` and upgrade; also accept plaintext if client skips `SSLRequest`.
    Optional,
    /// Require TLS; reject plaintext `StartupMessage` with `28000`.
    Required,
}

/// Async stream wrapper supporting plaintext or `rustls` TLS over any `AsyncRead + AsyncWrite`.
pub struct PgStream<S> {
    inner: StreamInner<S>,
}

impl<S> std::fmt::Debug for PgStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStream")
            .field("tls", &self.is_tls())
            .finish()
    }
}

enum StreamInner<S> {
    Plain(S),
    Tls {
        io: S,
        conn: Box<rustls::ServerConnection>,
        channel_binding: Option<[u8; 32]>,
    },
}

impl<S> PgStream<S> {
    pub fn plain(io: S) -> Self {
        Self {
            inner: StreamInner::Plain(io),
        }
    }

    pub fn from_tls(
        io: S,
        conn: rustls::ServerConnection,
        channel_binding: Option<[u8; 32]>,
    ) -> Self {
        Self {
            inner: StreamInner::Tls {
                io,
                conn: Box::new(conn),
                channel_binding,
            },
        }
    }

    pub fn is_tls(&self) -> bool {
        matches!(self.inner, StreamInner::Tls { .. })
    }

    /// Returns the SHA-256 `tls-server-end-point` channel-binding token if TLS is active.
    pub fn channel_binding(&self) -> Option<[u8; 32]> {
        match &self.inner {
            StreamInner::Plain(_) => None,
            StreamInner::Tls {
                channel_binding, ..
            } => *channel_binding,
        }
    }

    /// Consumes the stream and returns its parts (for `HandoffPayload`).
    pub fn into_parts(self) -> (S, Option<rustls::ServerConnection>, Option<[u8; 32]>) {
        match self.inner {
            StreamInner::Plain(io) => (io, None, None),
            StreamInner::Tls {
                io,
                conn,
                channel_binding,
            } => (io, Some(*conn), channel_binding),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PgStream<S> {
    /// Upgrades a plaintext stream to TLS using `config`, driving the handshake to completion.
    ///
    /// If `leaf_cert_der` is provided, computes the SHA-256 `tls-server-end-point` token.
    pub async fn upgrade_tls(
        self,
        config: Arc<rustls::ServerConfig>,
        leaf_cert_der: Option<&[u8]>,
    ) -> Result<Self, WireError> {
        let io = match self.inner {
            StreamInner::Plain(io) => io,
            StreamInner::Tls { .. } => {
                return Err(WireError::protocol("TLS is already active"));
            }
        };
        let conn = rustls::ServerConnection::new(config)
            .map_err(|e| WireError::Io(io::Error::other(e)))?;
        let channel_binding = leaf_cert_der.map(|der| {
            let hash = Sha256::digest(der);
            let mut out = [0u8; 32];
            out.copy_from_slice(&hash);
            out
        });
        let mut stream = Self::from_tls(io, conn, channel_binding);
        stream.complete_handshake().await?;
        Ok(stream)
    }

    async fn complete_handshake(&mut self) -> Result<(), WireError> {
        futures_lite::future::poll_fn(|cx| self.poll_handshake(cx)).await?;
        Ok(())
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let StreamInner::Tls { io, conn, .. } = &mut self.inner else {
            return Poll::Ready(Ok(()));
        };
        loop {
            while conn.wants_write() {
                match flush_tls_write(io, conn, cx) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                    Poll::Ready(Ok(_)) => {}
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
            if !conn.is_handshaking() {
                return Poll::Ready(Ok(()));
            }
            if conn.wants_read() {
                match pump_tls_read(io, conn, cx) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
                    }
                    Poll::Ready(Ok(_)) => {}
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
    }

    /// Writes all bytes and flushes the underlying stream.
    pub async fn write_all_and_flush(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data).await?;
        self.flush().await
    }
}

fn pump_tls_read<S: AsyncRead + Unpin>(
    io: &mut S,
    conn: &mut rustls::ServerConnection,
    cx: &mut Context<'_>,
) -> Poll<io::Result<usize>> {
    let mut tmp = [0u8; 4096];
    let n = match Pin::new(&mut *io).poll_read(cx, &mut tmp) {
        Poll::Ready(Ok(n)) => n,
        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
        Poll::Pending => return Poll::Pending,
    };
    if n == 0 {
        return Poll::Ready(Ok(0));
    }
    let mut slice = &tmp[..n];
    while !slice.is_empty() {
        let consumed = conn.read_tls(&mut slice)?;
        conn.process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if consumed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS deframer made zero progress with unread bytes",
            ))
            .into();
        }
    }
    Poll::Ready(Ok(n))
}

fn flush_tls_write<S: AsyncWrite + Unpin>(
    io: &mut S,
    conn: &mut rustls::ServerConnection,
    cx: &mut Context<'_>,
) -> Poll<io::Result<usize>> {
    struct SyncWriter<'a, 'b, S> {
        io: &'a mut S,
        cx: &'a mut Context<'b>,
        pending: bool,
    }
    impl<S: AsyncWrite + Unpin> Write for SyncWriter<'_, '_, S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match Pin::new(&mut *self.io).poll_write(self.cx, buf) {
                Poll::Ready(res) => res,
                Poll::Pending => {
                    self.pending = true;
                    Err(io::ErrorKind::WouldBlock.into())
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut w = SyncWriter {
        io,
        cx,
        pending: false,
    };
    match conn.write_tls(&mut w) {
        Ok(n) => Poll::Ready(Ok(n)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock && w.pending => Poll::Pending,
        Err(e) => Poll::Ready(Err(e)),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for PgStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            StreamInner::Plain(io) => Pin::new(io).poll_read(cx, buf),
            StreamInner::Tls { io, conn, .. } => loop {
                match conn.reader().read(buf) {
                    Ok(n) => return Poll::Ready(Ok(n)),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        match pump_tls_read(io, conn, cx) {
                            Poll::Ready(Ok(0)) => return Poll::Ready(Ok(0)),
                            Poll::Ready(Ok(_)) => continue,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    Err(e) => return Poll::Ready(Err(e)),
                }
            },
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for PgStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            StreamInner::Plain(io) => Pin::new(io).poll_write(cx, buf),
            StreamInner::Tls { io, conn, .. } => {
                // Propagate backpressure before buffering more plaintext in rustls.
                while conn.wants_write() {
                    match flush_tls_write(io, conn, cx) {
                        Poll::Ready(Ok(0)) => {
                            return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                        }
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                let n = conn.writer().write(buf)?;
                while conn.wants_write() {
                    match flush_tls_write(io, conn, cx) {
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => break,
                    }
                }
                Poll::Ready(Ok(n))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            StreamInner::Plain(io) => Pin::new(io).poll_flush(cx),
            StreamInner::Tls { io, conn, .. } => {
                while conn.wants_write() {
                    match flush_tls_write(io, conn, cx) {
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Pin::new(io).poll_flush(cx)
            }
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            StreamInner::Plain(io) => Pin::new(io).poll_close(cx),
            StreamInner::Tls { io, conn, .. } => {
                conn.send_close_notify();
                while conn.wants_write() {
                    match flush_tls_write(io, conn, cx) {
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Pin::new(io).poll_close(cx)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FaultMode, FaultyStream};
    use futures_lite::{AsyncReadExt, future::block_on};
    use std::{collections::VecDeque, sync::Mutex};

    #[derive(Clone)]
    struct DuplexEnd {
        rx: Arc<Mutex<VecDeque<u8>>>,
        tx: Arc<Mutex<VecDeque<u8>>>,
    }

    fn duplex_pair() -> (DuplexEnd, DuplexEnd) {
        let a_to_b = Arc::new(Mutex::new(VecDeque::new()));
        let b_to_a = Arc::new(Mutex::new(VecDeque::new()));
        (
            DuplexEnd {
                rx: b_to_a.clone(),
                tx: a_to_b.clone(),
            },
            DuplexEnd {
                rx: a_to_b,
                tx: b_to_a,
            },
        )
    }

    impl AsyncRead for DuplexEnd {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            let mut rx = self.rx.lock().unwrap();
            if rx.is_empty() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let n = buf.len().min(rx.len());
            for slot in &mut buf[..n] {
                *slot = rx.pop_front().unwrap();
            }
            Poll::Ready(Ok(n))
        }
    }

    impl AsyncWrite for DuplexEnd {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.tx.lock().unwrap().extend(buf);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn plaintext_backpressure_write_and_read() {
        block_on(async {
            let s = FaultyStream::new(b"ping".to_vec(), FaultMode::WriteBackpressure(1));
            let mut pg = PgStream::plain(s);
            assert!(!pg.is_tls());
            assert!(pg.channel_binding().is_none());

            let mut buf = [0u8; 4];
            pg.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");

            pg.write_all_and_flush(b"pong").await.unwrap();
            let (raw, tls, cb) = pg.into_parts();
            assert!(tls.is_none());
            assert!(cb.is_none());
            assert_eq!(raw.written(), b"pong");
        });
    }

    #[test]
    fn tls_upgrade_and_channel_binding_token() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            cert.key_pair.serialize_der().into(),
        );
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.cert.der().clone()], key_der)
                .unwrap(),
        );

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert.cert.der().clone()).unwrap();
        let client_cfg = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(root_store)
                .with_no_client_auth(),
        );

        let (server_end, client_end) = duplex_pair();
        let expected_cb: [u8; 32] = Sha256::digest(&cert_der).into();

        let client_handle = std::thread::spawn(move || {
            let server_name = "localhost".try_into().unwrap();
            let mut client = rustls::ClientConnection::new(client_cfg, server_name).unwrap();
            let mut io = client_end;
            block_on(async {
                loop {
                    while client.wants_write() {
                        let mut out = Vec::new();
                        client.write_tls(&mut out).unwrap();
                        io.write_all(&out).await.unwrap();
                    }
                    if !client.is_handshaking() {
                        break;
                    }
                    let mut tmp = [0u8; 4096];
                    let n = io.read(&mut tmp).await.unwrap();
                    let mut slice = &tmp[..n];
                    client.read_tls(&mut slice).unwrap();
                    client.process_new_packets().unwrap();
                }
                client.writer().write_all(b"hello-tls").unwrap();
                let mut out = Vec::new();
                client.write_tls(&mut out).unwrap();
                io.write_all(&out).await.unwrap();
            });
        });

        block_on(async {
            let pg = PgStream::plain(server_end)
                .upgrade_tls(server_cfg, Some(&cert_der))
                .await
                .unwrap();
            assert!(pg.is_tls());
            assert_eq!(pg.channel_binding(), Some(expected_cb));

            let mut pg = pg;
            let mut buf = [0u8; 9];
            pg.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello-tls");
        });

        client_handle.join().unwrap();
    }
}
