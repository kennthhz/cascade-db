//! PostgreSQL 18 startup packet state machine (`GSSENCRequest`, `SSLRequest`,
//! `CancelRequest`, `StartupMessage`, `options`, `client_encoding`, `leftover`).

use std::sync::Arc;

use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::{
    codec::{FrameDecoder, FrameLimits},
    error::{WireError, sqlstate},
    msg::{CancelKey, ProtocolVersion, StartupPacket},
    transport::{PgStream, TlsPolicy},
};

/// Configuration for the startup negotiation state machine.
pub struct StartupConfig {
    pub tls_policy: TlsPolicy,
    pub tls_config: Option<Arc<rustls::ServerConfig>>,
    pub leaf_cert_der: Option<Vec<u8>>,
    pub frame_limits: FrameLimits,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            tls_policy: TlsPolicy::Disabled,
            tls_config: None,
            leaf_cert_der: None,
            frame_limits: FrameLimits::default(),
        }
    }
}

/// Validated `StartupMessage` ready for placement and authentication.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStartup {
    pub version: ProtocolVersion,
    pub requested_minor: u16,
    pub user: String,
    pub database: String,
    pub params: Vec<(String, String)>,
    pub unrecognized_pq_opts: Vec<String>,
}

impl ParsedStartup {
    /// Constructor for adapters and tests handing a pre-parsed startup
    /// across a hand-off boundary (the canonical path is `read_startup`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        version: ProtocolVersion,
        requested_minor: u16,
        user: impl Into<String>,
        database: impl Into<String>,
        params: Vec<(String, String)>,
        unrecognized_pq_opts: Vec<String>,
    ) -> Self {
        Self {
            version,
            requested_minor,
            user: user.into(),
            database: database.into(),
            params,
            unrecognized_pq_opts,
        }
    }
}



/// Result of the startup packet state machine.
#[non_exhaustive]
#[derive(Debug)]
pub enum StartupOutcome<S> {
    Startup {
        stream: PgStream<S>,
        msg: ParsedStartup,
        leftover: Vec<u8>,
    },
    Cancel(CancelKey),
}

/// Drives the PG 18 startup packet state machine on `stream`.
pub async fn read_startup<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: PgStream<S>,
    cfg: &StartupConfig,
) -> Result<StartupOutcome<S>, WireError> {
    let mut dec = FrameDecoder::new(cfg.frame_limits);
    let mut seen_gss = false;
    let mut seen_ssl = false;

    loop {
        let pkt = read_next_startup_packet(&mut stream, &mut dec).await?;
        match pkt {
            StartupPacket::GssEncRequest => {
                if seen_gss || stream.is_tls() {
                    return Err(WireError::protocol("duplicate or post-TLS GSSENCRequest"));
                }
                seen_gss = true;
                stream.write_all_and_flush(b"N").await?;
            }
            StartupPacket::SslRequest => {
                if seen_ssl || stream.is_tls() {
                    return Err(WireError::protocol("duplicate or post-TLS SSLRequest"));
                }
                seen_ssl = true;
                match (&cfg.tls_policy, &cfg.tls_config) {
                    (TlsPolicy::Disabled, _) | (_, None) => {
                        stream.write_all_and_flush(b"N").await?;
                    }
                    (TlsPolicy::Optional | TlsPolicy::Required, Some(tls_cfg)) => {
                        stream.write_all_and_flush(b"S").await?;
                        stream = stream
                            .upgrade_tls(tls_cfg.clone(), cfg.leaf_cert_der.as_deref())
                            .await?;
                    }
                }
            }
            StartupPacket::CancelRequest(key) => {
                return Ok(StartupOutcome::Cancel(key));
            }
            StartupPacket::Startup(raw) => {
                if cfg.tls_policy == TlsPolicy::Required && !stream.is_tls() {
                    return Err(WireError::ProtocolViolation {
                        code: sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
                        message: "TLS is required by server policy".into(),
                    });
                }
                let msg = validate_startup(raw)?;
                let leftover = dec.take_leftover();
                return Ok(StartupOutcome::Startup {
                    stream,
                    msg,
                    leftover,
                });
            }
        }
    }
}

async fn read_next_startup_packet<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut PgStream<S>,
    dec: &mut FrameDecoder,
) -> Result<StartupPacket, WireError> {
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pkt) = dec.try_decode_startup()? {
            return Ok(pkt);
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(WireError::UnexpectedEof);
        }
        dec.push_bytes(&tmp[..n]);
    }
}

fn validate_startup(raw: crate::msg::StartupMessage) -> Result<ParsedStartup, WireError> {
    if raw.major != 3 {
        return Err(WireError::UnsupportedFeature(format!(
            "unsupported protocol major version {}",
            raw.major
        )));
    }
    let version = if raw.minor == 0 {
        ProtocolVersion::V3_0
    } else {
        ProtocolVersion::V3_2
    };

    let mut user: Option<String> = None;
    let mut database: Option<String> = None;
    let mut params = Vec::new();
    let mut unrecognized_pq_opts = Vec::new();

    for (k, v) in raw.params {
        if k.starts_with("_pq_.") {
            unrecognized_pq_opts.push(k);
            continue;
        }
        match k.as_str() {
            "user" => user = Some(v),
            "database" => database = Some(v),
            "replication" if !v.is_empty() && v != "false" && v != "0" && v != "off" => {
                return Err(WireError::UnsupportedFeature(
                    "replication protocol is not supported".into(),
                ));
            }
            "client_encoding" => {
                let upper = v.to_ascii_uppercase();
                if upper != "UTF8" && upper != "UTF-8" && upper != "UNICODE" {
                    return Err(WireError::UnsupportedFeature(format!(
                        "unsupported client_encoding '{v}' (only UTF8 is supported)"
                    )));
                }
                params.push((k, "UTF8".into()));
            }
            "options" => {
                parse_options_into(&v, &mut params);
            }
            _ => params.push((k, v)),
        }
    }

    let user = user.filter(|u| !u.is_empty()).ok_or_else(|| {
        WireError::ProtocolViolation {
            code: sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
            message: "no PostgreSQL user name specified in startup packet".into(),
        }
    })?;
    let database = database.filter(|d| !d.is_empty()).unwrap_or_else(|| user.clone());

    Ok(ParsedStartup {
        version,
        requested_minor: raw.minor,
        user,
        database,
        params,
        unrecognized_pq_opts,
    })
}

/// Parses PostgreSQL `options` startup parameter (`-c key=val` and `--key=val`).
fn parse_options_into(options: &str, out: &mut Vec<(String, String)>) {
    let mut tokens = options.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "-c" {
            if let Some(kv) = tokens.next() {
                if let Some((k, v)) = kv.split_once('=') {
                    out.push((k.to_owned(), v.to_owned()));
                }
            }
        } else if let Some(kv) = tok.strip_prefix("-c") {
            if let Some((k, v)) = kv.split_once('=') {
                out.push((k.to_owned(), v.to_owned()));
            }
        } else if let Some(kv) = tok.strip_prefix("--") {
            if let Some((k, v)) = kv.split_once('=') {
                out.push((k.to_owned(), v.to_owned()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CANCEL_REQUEST_CODE, GSSENC_REQUEST_CODE, PROTOCOL_3_0, PROTOCOL_3_2, SSL_REQUEST_CODE,
        testutil::{FaultMode, FaultyStream},
    };
    use futures_lite::future::block_on;

    fn startup_pkt(code: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(&code.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn gss_ssl_startup_options_and_leftover() {
        block_on(async {
            let mut input = Vec::new();
            input.extend(startup_pkt(GSSENC_REQUEST_CODE, &[]));
            input.extend(startup_pkt(SSL_REQUEST_CODE, &[]));
            input.extend(startup_pkt(
                PROTOCOL_3_2,
                b"user\0alice\0options\0-c search_path=app --statement_timeout=5000\0_pq_.foo\x001\0client_encoding\0UTF8\0\0",
            ));
            input.extend_from_slice(b"PIPELINED");

            // Normal chunked read pulls pipelined bytes into `leftover`
            let stream = PgStream::plain(FaultyStream::new(input.clone(), FaultMode::None));
            let outcome = read_startup(stream, &StartupConfig::default()).await.unwrap();
            let StartupOutcome::Startup {
                stream,
                msg,
                leftover,
            } = outcome
            else {
                panic!("expected Startup");
            };
            assert_eq!(msg.version, ProtocolVersion::V3_2);
            assert_eq!(msg.user, "alice");
            assert_eq!(msg.database, "alice"); // defaulted to user
            assert_eq!(msg.unrecognized_pq_opts, vec!["_pq_.foo"]);
            assert!(msg.params.contains(&("search_path".into(), "app".into())));
            assert!(
                msg.params
                    .contains(&("statement_timeout".into(), "5000".into()))
            );
            assert_eq!(leftover, b"PIPELINED");
            let (raw, _, _) = stream.into_parts();
            assert_eq!(raw.written(), b"NN");

            // ByteAtATime incremental startup parsing also succeeds
            let stream = PgStream::plain(FaultyStream::new(input, FaultMode::ByteAtATime));
            assert!(matches!(
                read_startup(stream, &StartupConfig::default()).await.unwrap(),
                StartupOutcome::Startup { .. }
            ));
        });
    }

    #[test]
    fn startup_rejects_tls_required_duplicate_ssl_replication_encoding_and_missing_user() {
        block_on(async {
            // TlsPolicy::Required rejects plaintext StartupMessage -> 28000
            let cfg_req = StartupConfig {
                tls_policy: TlsPolicy::Required,
                ..Default::default()
            };
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"user\0a\0\0"),
                FaultMode::None,
            ));
            assert_eq!(
                read_startup(s, &cfg_req).await.unwrap_err().sqlstate(),
                "28000"
            );

            // Duplicate SSLRequest -> 08P01
            let mut dup = startup_pkt(SSL_REQUEST_CODE, &[]);
            dup.extend(startup_pkt(SSL_REQUEST_CODE, &[]));
            let s = PgStream::plain(FaultyStream::new(dup, FaultMode::None));
            assert_eq!(
                read_startup(s, &StartupConfig::default())
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "08P01"
            );

            // replication=true -> 0A000
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"user\0a\0replication\0true\0\0"),
                FaultMode::None,
            ));
            assert_eq!(
                read_startup(s, &StartupConfig::default())
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "0A000"
            );

            // client_encoding=LATIN1 -> 0A000
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"user\0a\0client_encoding\0LATIN1\0\0"),
                FaultMode::None,
            ));
            assert_eq!(
                read_startup(s, &StartupConfig::default())
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "0A000"
            );

            // Missing user -> 28000
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(PROTOCOL_3_0, b"database\0app\0\0"),
                FaultMode::None,
            ));
            assert_eq!(
                read_startup(s, &StartupConfig::default())
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "28000"
            );

            // Unsupported major version (2.0) -> 0A000
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(2 << 16, b"user\0a\0\0"),
                FaultMode::None,
            ));
            assert_eq!(
                read_startup(s, &StartupConfig::default())
                    .await
                    .unwrap_err()
                    .sqlstate(),
                "0A000"
            );

            // CancelRequest
            let s = PgStream::plain(FaultyStream::new(
                startup_pkt(CANCEL_REQUEST_CODE, &[0, 0, 0, 7, 0, 0, 0, 9]),
                FaultMode::None,
            ));
            assert!(matches!(
                read_startup(s, &StartupConfig::default()).await.unwrap(),
                StartupOutcome::Cancel(CancelKey::V3_0 { pid: 7, secret: 9 })
            ));
        });
    }
}
