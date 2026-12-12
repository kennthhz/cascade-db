//! Bounded, coalescing PostgreSQL 18 backend frame encoder.

use crate::{
    codec::FrameLimits,
    error::{ErrorFields, WireError},
    msg::{AuthRequest, BackendMsg, CancelKey, FieldDesc},
};

/// Encodes `BackendMsg`s into a coalesced byte buffer with high-water flush signaling
/// and idle buffer shrinking (50k-connection memory budget).
pub struct FrameEncoder {
    buf: Vec<u8>,
    limits: FrameLimits,
}

impl FrameEncoder {
    pub fn new(limits: FrameLimits) -> Self {
        Self {
            buf: Vec::with_capacity(limits.initial_buf_cap),
            limits,
        }
    }

    /// Encodes `msg` into the internal buffer. On error, the buffer is rolled back
    /// so no partial frame bytes are ever left behind.
    pub fn encode(&mut self, msg: &BackendMsg) -> Result<(), WireError> {
        match msg {
            BackendMsg::Authentication(auth) => self.encode_auth(auth),
            BackendMsg::NegotiateProtocolVersion {
                newest_minor,
                unrecognized_options,
            } => self.write_framed(b'v', |b| {
                let count = u32::try_from(unrecognized_options.len())
                    .map_err(|_| WireError::protocol("too many unrecognized options"))?;
                b.extend_from_slice(&newest_minor.to_be_bytes());
                b.extend_from_slice(&count.to_be_bytes());
                for opt in unrecognized_options {
                    write_cstr(b, opt)?;
                }
                Ok(())
            }),
            BackendMsg::ParameterStatus { name, value } => self.write_framed(b'S', |b| {
                write_cstr(b, name)?;
                write_cstr(b, value)
            }),
            BackendMsg::BackendKeyData(key) => self.write_framed(b'K', |b| {
                match key {
                    CancelKey::V3_0 { pid, secret } => {
                        b.extend_from_slice(&pid.to_be_bytes());
                        b.extend_from_slice(&secret.to_be_bytes());
                    }
                    CancelKey::V3_2 { key } => {
                        b.extend_from_slice(key);
                    }
                }
                Ok(())
            }),
            BackendMsg::ReadyForQuery(status) => self.write_framed(b'Z', |b| {
                b.push(status.as_byte());
                Ok(())
            }),
            BackendMsg::ParseComplete => self.write_framed(b'1', |_| Ok(())),
            BackendMsg::BindComplete => self.write_framed(b'2', |_| Ok(())),
            BackendMsg::CloseComplete => self.write_framed(b'3', |_| Ok(())),
            BackendMsg::NoData => self.write_framed(b'n', |_| Ok(())),
            BackendMsg::EmptyQueryResponse => self.write_framed(b'I', |_| Ok(())),
            BackendMsg::ParameterDescription(oids) => self.write_framed(b't', |b| {
                let count = i16::try_from(oids.len())
                    .map_err(|_| WireError::protocol("too many parameters in ParameterDescription"))?;
                b.extend_from_slice(&count.to_be_bytes());
                for oid in oids {
                    b.extend_from_slice(&oid.to_be_bytes());
                }
                Ok(())
            }),
            BackendMsg::RowDescription(fields) => {
                self.write_framed(b'T', |b| encode_row_desc(b, fields))
            }
            BackendMsg::DataRow(cols) => self.write_framed(b'D', |b| {
                let count = i16::try_from(cols.len())
                    .map_err(|_| WireError::protocol("too many columns in DataRow"))?;
                b.extend_from_slice(&count.to_be_bytes());
                for col in cols {
                    match col {
                        None => b.extend_from_slice(&(-1_i32).to_be_bytes()),
                        Some(bytes) => {
                            let len = i32::try_from(bytes.len())
                                .map_err(|_| WireError::protocol("column value exceeds i32::MAX"))?;
                            b.extend_from_slice(&len.to_be_bytes());
                            b.extend_from_slice(bytes);
                        }
                    }
                }
                Ok(())
            }),
            BackendMsg::CommandComplete(tag) => self.write_framed(b'C', |b| write_cstr(b, tag)),
            BackendMsg::PortalSuspended => self.write_framed(b's', |_| Ok(())),
            BackendMsg::CopyInResponse {
                format,
                column_formats,
            } => self.write_framed(b'G', |b| {
                let count = i16::try_from(column_formats.len())
                    .map_err(|_| WireError::protocol("too many columns in CopyInResponse"))?;
                b.push(*format as u8);
                b.extend_from_slice(&count.to_be_bytes());
                for f in column_formats {
                    b.extend_from_slice(&(*f as i16).to_be_bytes());
                }
                Ok(())
            }),
            BackendMsg::CopyOutResponse {
                format,
                column_formats,
            } => self.write_framed(b'H', |b| {
                let count = i16::try_from(column_formats.len())
                    .map_err(|_| WireError::protocol("too many columns in CopyOutResponse"))?;
                b.push(*format as u8);
                b.extend_from_slice(&count.to_be_bytes());
                for f in column_formats {
                    b.extend_from_slice(&(*f as i16).to_be_bytes());
                }
                Ok(())
            }),
            BackendMsg::CopyData(data) => self.write_framed(b'd', |b| {
                b.extend_from_slice(data);
                Ok(())
            }),
            BackendMsg::CopyDone => self.write_framed(b'c', |_| Ok(())),
            BackendMsg::ErrorResponse(fields) => {
                self.write_framed(b'E', |b| encode_error_fields(b, fields))
            }
            BackendMsg::NoticeResponse(fields) => {
                self.write_framed(b'N', |b| encode_error_fields(b, fields))
            }
            BackendMsg::NotificationResponse {
                pid,
                channel,
                payload,
            } => self.write_framed(b'A', |b| {
                b.extend_from_slice(&pid.to_be_bytes());
                write_cstr(b, channel)?;
                write_cstr(b, payload)
            }),
        }
    }

    fn encode_auth(&mut self, auth: &AuthRequest) -> Result<(), WireError> {
        self.write_framed(b'R', |b| {
            match auth {
                AuthRequest::Ok => b.extend_from_slice(&0_u32.to_be_bytes()),
                AuthRequest::CleartextPassword => b.extend_from_slice(&3_u32.to_be_bytes()),
                AuthRequest::Md5Password(salt) => {
                    b.extend_from_slice(&5_u32.to_be_bytes());
                    b.extend_from_slice(salt);
                }
                AuthRequest::Sasl(mechs) => {
                    b.extend_from_slice(&10_u32.to_be_bytes());
                    for m in mechs {
                        write_cstr(b, m)?;
                    }
                    b.push(0); // list terminator
                }
                AuthRequest::SaslContinue(data) => {
                    b.extend_from_slice(&11_u32.to_be_bytes());
                    b.extend_from_slice(data);
                }
                AuthRequest::SaslFinal(data) => {
                    b.extend_from_slice(&12_u32.to_be_bytes());
                    b.extend_from_slice(data);
                }
            }
            Ok(())
        })
    }

    fn write_framed(
        &mut self,
        tag: u8,
        body: impl FnOnce(&mut Vec<u8>) -> Result<(), WireError>,
    ) -> Result<(), WireError> {
        let start = self.buf.len();
        self.buf.push(tag);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0_u32.to_be_bytes());
        if let Err(e) = body(&mut self.buf) {
            self.buf.truncate(start);
            return Err(e);
        }
        let frame_len = match u32::try_from(self.buf.len() - len_pos) {
            Ok(n) => n,
            Err(_) => {
                self.buf.truncate(start);
                return Err(WireError::protocol("encoded frame exceeds u32::MAX"));
            }
        };
        self.buf[len_pos..len_pos + 4].copy_from_slice(&frame_len.to_be_bytes());
        Ok(())
    }

    /// Returns true if buffered bytes reached or exceeded `write_high_water`.
    pub fn should_flush(&self) -> bool {
        self.buf.len() >= self.limits.write_high_water
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Shrinks the write buffer back to `initial_buf_cap` when idle.
    pub fn shrink_idle_buffers(&mut self) {
        if self.buf.is_empty() && self.buf.capacity() > self.limits.initial_buf_cap {
            self.buf.shrink_to(self.limits.initial_buf_cap);
        }
    }
}

fn write_cstr(buf: &mut Vec<u8>, s: &str) -> Result<(), WireError> {
    if s.as_bytes().contains(&0) {
        return Err(WireError::protocol("interior NUL byte in wire string"));
    }
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    Ok(())
}

fn encode_row_desc(buf: &mut Vec<u8>, fields: &[FieldDesc]) -> Result<(), WireError> {
    let count = i16::try_from(fields.len())
        .map_err(|_| WireError::protocol("too many columns in RowDescription"))?;
    buf.extend_from_slice(&count.to_be_bytes());
    for f in fields {
        write_cstr(buf, &f.name)?;
        buf.extend_from_slice(&f.table_oid.to_be_bytes());
        buf.extend_from_slice(&f.column_attnum.to_be_bytes());
        buf.extend_from_slice(&f.type_oid.to_be_bytes());
        buf.extend_from_slice(&f.type_size.to_be_bytes());
        buf.extend_from_slice(&f.type_mod.to_be_bytes());
        buf.extend_from_slice(&(f.format as i16).to_be_bytes());
    }
    Ok(())
}

fn encode_error_fields(buf: &mut Vec<u8>, f: &ErrorFields) -> Result<(), WireError> {
    let sev = f.severity.as_str();
    buf.push(b'S');
    write_cstr(buf, sev)?;
    buf.push(b'V');
    write_cstr(buf, sev)?;
    buf.push(b'C');
    write_cstr(buf, &f.code)?;
    buf.push(b'M');
    write_cstr(buf, &f.message)?;
    if let Some(d) = &f.detail {
        buf.push(b'D');
        write_cstr(buf, d)?;
    }
    if let Some(h) = &f.hint {
        buf.push(b'H');
        write_cstr(buf, h)?;
    }
    if let Some(p) = f.position {
        buf.push(b'P');
        write_cstr(buf, &p.to_string())?;
    }
    if let Some(s) = &f.schema {
        buf.push(b's');
        write_cstr(buf, s)?;
    }
    if let Some(t) = &f.table {
        buf.push(b't');
        write_cstr(buf, t)?;
    }
    if let Some(c) = &f.column {
        buf.push(b'c');
        write_cstr(buf, c)?;
    }
    if let Some(n) = &f.constraint {
        buf.push(b'n');
        write_cstr(buf, n)?;
    }
    buf.push(0); // terminator
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{CopyFormat, FormatCode, TxnStatus};

    fn enc(msg: &BackendMsg) -> Vec<u8> {
        let mut e = FrameEncoder::new(FrameLimits::default());
        e.encode(msg).unwrap();
        e.as_bytes().to_vec()
    }

    #[test]
    fn golden_auth_messages() {
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::Ok)),
            vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0]
        );
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::CleartextPassword)),
            vec![b'R', 0, 0, 0, 8, 0, 0, 0, 3]
        );
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::Md5Password([1, 2, 3, 4]))),
            vec![b'R', 0, 0, 0, 12, 0, 0, 0, 5, 1, 2, 3, 4]
        );
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::Sasl(vec![
                "SCRAM-SHA-256".into()
            ]))),
            [
                &[b'R', 0, 0, 0, 23, 0, 0, 0, 10][..],
                b"SCRAM-SHA-256\0\0"
            ]
            .concat()
        );
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::SaslContinue(b"abc".to_vec()))),
            vec![b'R', 0, 0, 0, 11, 0, 0, 0, 11, b'a', b'b', b'c']
        );
        assert_eq!(
            enc(&BackendMsg::Authentication(AuthRequest::SaslFinal(b"v=1".to_vec()))),
            vec![b'R', 0, 0, 0, 11, 0, 0, 0, 12, b'v', b'=', b'1']
        );
    }

    #[test]
    fn golden_negotiate_param_key_ready() {
        assert_eq!(
            enc(&BackendMsg::NegotiateProtocolVersion {
                newest_minor: 2,
                unrecognized_options: vec!["_pq_.x".into()],
            }),
            [
                &[b'v', 0, 0, 0, 19, 0, 0, 0, 2, 0, 0, 0, 1][..],
                b"_pq_.x\0"
            ]
            .concat()
        );
        assert_eq!(
            enc(&BackendMsg::ParameterStatus {
                name: "k".into(),
                value: "v".into(),
            }),
            vec![b'S', 0, 0, 0, 8, b'k', 0, b'v', 0]
        );
        assert_eq!(
            enc(&BackendMsg::BackendKeyData(CancelKey::V3_0 {
                pid: 1,
                secret: 2,
            })),
            vec![b'K', 0, 0, 0, 12, 0, 0, 0, 1, 0, 0, 0, 2]
        );
        assert_eq!(
            enc(&BackendMsg::BackendKeyData(CancelKey::V3_2 {
                key: vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee],
            })),
            vec![b'K', 0, 0, 0, 9, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]
        );
        assert_eq!(
            enc(&BackendMsg::ReadyForQuery(TxnStatus::Idle)),
            vec![b'Z', 0, 0, 0, 5, b'I']
        );
        assert_eq!(
            enc(&BackendMsg::ReadyForQuery(TxnStatus::InTxn)),
            vec![b'Z', 0, 0, 0, 5, b'T']
        );
        assert_eq!(
            enc(&BackendMsg::ReadyForQuery(TxnStatus::FailedTxn)),
            vec![b'Z', 0, 0, 0, 5, b'E']
        );
    }

    #[test]
    fn golden_query_and_copy_and_error_messages() {
        assert_eq!(enc(&BackendMsg::ParseComplete), vec![b'1', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::BindComplete), vec![b'2', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::CloseComplete), vec![b'3', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::NoData), vec![b'n', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::EmptyQueryResponse), vec![b'I', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::PortalSuspended), vec![b's', 0, 0, 0, 4]);
        assert_eq!(enc(&BackendMsg::CopyDone), vec![b'c', 0, 0, 0, 4]);

        assert_eq!(
            enc(&BackendMsg::ParameterDescription(vec![23, 25])),
            vec![b't', 0, 0, 0, 14, 0, 2, 0, 0, 0, 23, 0, 0, 0, 25]
        );
        assert_eq!(
            enc(&BackendMsg::RowDescription(vec![FieldDesc {
                name: "id".into(),
                table_oid: 10,
                column_attnum: 1,
                type_oid: 23,
                type_size: 4,
                type_mod: -1,
                format: FormatCode::Text,
            }])),
            [
                &[b'T', 0, 0, 0, 27, 0, 1][..],
                b"id\0",
                &[0, 0, 0, 10, 0, 1, 0, 0, 0, 23, 0, 4, 0xff, 0xff, 0xff, 0xff, 0, 0],
            ]
            .concat()
        );
        assert_eq!(
            enc(&BackendMsg::DataRow(vec![
                None,
                Some(vec![]),
                Some(b"hi".to_vec()),
            ])),
            vec![
                b'D', 0, 0, 0, 20, 0, 3, // 3 cols
                0xff, 0xff, 0xff, 0xff, // NULL (-1)
                0, 0, 0, 0, // empty (0)
                0, 0, 0, 2, b'h', b'i', // "hi"
            ]
        );
        assert_eq!(
            enc(&BackendMsg::CommandComplete("SELECT 1".into())),
            [&[b'C', 0, 0, 0, 13][..], b"SELECT 1\0"].concat()
        );
        assert_eq!(
            enc(&BackendMsg::CopyInResponse {
                format: CopyFormat::Text,
                column_formats: vec![FormatCode::Text, FormatCode::Binary],
            }),
            vec![b'G', 0, 0, 0, 11, 0, 0, 2, 0, 0, 0, 1]
        );
        assert_eq!(
            enc(&BackendMsg::CopyOutResponse {
                format: CopyFormat::Binary,
                column_formats: vec![FormatCode::Binary],
            }),
            vec![b'H', 0, 0, 0, 9, 1, 0, 1, 0, 1]
        );
        assert_eq!(
            enc(&BackendMsg::CopyData(b"xy".to_vec())),
            vec![b'd', 0, 0, 0, 6, b'x', b'y']
        );
        assert_eq!(
            enc(&BackendMsg::NotificationResponse {
                pid: 7,
                channel: "ch".into(),
                payload: "p".into(),
            }),
            [&[b'A', 0, 0, 0, 13, 0, 0, 0, 7][..], b"ch\0p\0"].concat()
        );

        let err = ErrorFields::error("08P01", "bad");
        assert_eq!(
            enc(&BackendMsg::ErrorResponse(err.clone())),
            [
                &[b'E', 0, 0, 0, 31][..],
                b"SERROR\0VERROR\0C08P01\0Mbad\0\0"
            ]
            .concat()
        );
        assert_eq!(
            enc(&BackendMsg::NoticeResponse(err)),
            [
                &[b'N', 0, 0, 0, 31][..],
                b"SERROR\0VERROR\0C08P01\0Mbad\0\0"
            ]
            .concat()
        );
    }

    #[test]
    fn high_water_and_idle_buffer_shrink() {
        let limits = FrameLimits {
            max_frame_bytes: 1024 * 1024,
            initial_buf_cap: 128,
            write_high_water: 256,
        };
        let mut e = FrameEncoder::new(limits);
        assert!(!e.should_flush());
        e.encode(&BackendMsg::CopyData(vec![b'a'; 512])).unwrap();
        assert!(e.should_flush());
        assert!(e.capacity() >= 512);

        e.clear();
        e.shrink_idle_buffers();
        assert!(e.capacity() <= 256);
    }

    #[test]
    fn encoder_rejects_interior_nul_and_rolls_back_buffer() {
        let mut e = FrameEncoder::new(FrameLimits::default());
        e.encode(&BackendMsg::ParseComplete).unwrap();
        let before = e.as_bytes().len();

        let err = e
            .encode(&BackendMsg::CommandComplete("SELECT\x001".into()))
            .unwrap_err();
        assert_eq!(err.sqlstate(), "08P01");
        // No partial frame bytes left in buffer
        assert_eq!(e.as_bytes().len(), before);
    }

    #[test]
    fn encoder_rejects_column_count_overflow() {
        let mut e = FrameEncoder::new(FrameLimits::default());
        let too_many = vec![None; (i16::MAX as usize) + 1];
        let err = e.encode(&BackendMsg::DataRow(too_many)).unwrap_err();
        assert_eq!(err.sqlstate(), "08P01");
        assert!(e.as_bytes().is_empty());
    }
}
