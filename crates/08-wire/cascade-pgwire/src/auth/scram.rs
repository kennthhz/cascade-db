//! SCRAM-SHA-256 and SCRAM-SHA-256-PLUS (RFC 5802 / 7677) server state machine.
//!
//! Uses constant-time proof comparison (`subtle::ConstantTimeEq`), `ZeroizeOnDrop`
//! on secret material, and injected `WireRng` for deterministic server nonces.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    WireRng,
    error::{WireError, sqlstate},
};

type HmacSha256 = Hmac<Sha256>;

/// Stored SCRAM-SHA-256 verifier for a role (zeroized on drop).
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ScramVerifier {
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl ScramVerifier {
    /// Derives a SCRAM-SHA-256 verifier from a plaintext password (for tests and role creation).
    pub fn from_password(password: &str, salt: &[u8], iterations: u32) -> Self {
        let salted = pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();
        let server_key = hmac_sha256(&salted, b"Server Key");
        Self {
            iterations,
            salt: salt.to_vec(),
            stored_key,
            server_key,
        }
    }
}

/// Server-side SCRAM-SHA-256 / `-PLUS` exchange state.
#[derive(ZeroizeOnDrop)]
pub struct ScramServer {
    verifier: Option<ScramVerifier>,
    #[zeroize(skip)]
    channel_binding: Option<[u8; 32]>,
    #[zeroize(skip)]
    use_plus: bool,
    gs2_header: String,
    client_first_bare: String,
    server_first: String,
    full_nonce: String,
}

impl ScramServer {
    /// Creates a real SCRAM server state for an existing role.
    pub fn new(verifier: ScramVerifier, channel_binding: Option<[u8; 32]>) -> Self {
        Self {
            verifier: Some(verifier),
            channel_binding,
            use_plus: false,
            gs2_header: String::new(),
            client_first_bare: String::new(),
            server_first: String::new(),
            full_nonce: String::new(),
        }
    }

    /// Creates a dummy SCRAM server state for an unknown user/database (always fails `28P01`).
    pub fn dummy(channel_binding: Option<[u8; 32]>) -> Self {
        Self {
            verifier: None,
            channel_binding,
            use_plus: false,
            gs2_header: String::new(),
            client_first_bare: String::new(),
            server_first: String::new(),
            full_nonce: String::new(),
        }
    }

    /// Returns the SASL mechanisms to advertise in `AuthenticationSASL`.
    pub fn advertised_mechanisms(&self) -> Vec<String> {
        if self.channel_binding.is_some() {
            vec!["SCRAM-SHA-256-PLUS".into(), "SCRAM-SHA-256".into()]
        } else {
            vec!["SCRAM-SHA-256".into()]
        }
    }

    /// Processes `SASLInitialResponse` payload (`mechanism\0` + 4B len + client-first-message)
    /// and returns the `server-first-message` bytes for `AuthenticationSASLContinue`.
    pub fn handle_client_first(
        &mut self,
        payload: &[u8],
        rng: &mut dyn WireRng,
    ) -> Result<Vec<u8>, WireError> {
        let nul = payload
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| WireError::protocol("missing SASL mechanism NUL"))?;
        let mech = std::str::from_utf8(&payload[..nul])?;
        self.use_plus = match mech {
            "SCRAM-SHA-256" => false,
            "SCRAM-SHA-256-PLUS" if self.channel_binding.is_some() => true,
            _ => return Err(WireError::protocol(format!("unsupported SASL mechanism '{mech}'"))),
        };
        let rest = &payload[nul + 1..];
        if rest.len() < 4 {
            return Err(WireError::protocol("truncated SASL initial response length"));
        }
        let len = i32::from_be_bytes(rest[0..4].try_into().unwrap());
        if len < 0 || rest.len() != 4 + (len as usize) {
            return Err(WireError::protocol("invalid SASL initial response length"));
        }
        let client_first = std::str::from_utf8(&rest[4..])?;

        // GS2 header: "n,," | "y,," | "p=tls-server-end-point,,"
        let (gs2, bare) = split_gs2_header(client_first)?;
        if self.use_plus {
            if gs2 != "p=tls-server-end-point,," {
                return Err(auth_failed());
            }
        } else {
            if gs2.starts_with("p=") {
                return Err(auth_failed());
            }
            // RFC 5802 §6 downgrade protection: if server supports PLUS, reject `y,,`.
            if self.channel_binding.is_some() && gs2 == "y,," {
                return Err(auth_failed());
            }
            if gs2 != "n,," && gs2 != "y,," {
                return Err(auth_failed());
            }
        }
        self.gs2_header = gs2.to_owned();

        let client_nonce = bare
            .split(',')
            .find_map(|p| p.strip_prefix("r="))
            .filter(|r| !r.is_empty())
            .ok_or_else(|| WireError::protocol("missing client nonce in SCRAM"))?;

        let mut server_nonce_bytes = [0u8; 18];
        rng.fill_bytes(&mut server_nonce_bytes);
        let server_nonce = B64.encode(server_nonce_bytes);
        self.full_nonce = format!("{client_nonce}{server_nonce}");
        self.client_first_bare = bare.to_owned();

        let (salt_b64, iterations) = match &self.verifier {
            Some(v) => (B64.encode(&v.salt), v.iterations),
            None => {
                let mut fake_salt = [0u8; 16];
                rng.fill_bytes(&mut fake_salt);
                (B64.encode(fake_salt), 4096)
            }
        };

        self.server_first = format!("r={},s={},i={}", self.full_nonce, salt_b64, iterations);
        Ok(self.server_first.as_bytes().to_vec())
    }

    /// Processes `SASLResponse` (`client-final-message`) and returns `server-final-message`
    /// (`v=<base64>`) on success, or `28P01` on authentication failure.
    pub fn handle_client_final(&self, payload: &[u8]) -> Result<Vec<u8>, WireError> {
        let client_final = std::str::from_utf8(payload)?;
        let (without_proof, proof_b64) = client_final
            .rsplit_once(",p=")
            .ok_or_else(|| WireError::protocol("missing proof in SCRAM client-final"))?;

        let mut c_val: Option<&str> = None;
        let mut r_val: Option<&str> = None;
        for part in without_proof.split(',') {
            if let Some(v) = part.strip_prefix("c=") {
                c_val = Some(v);
            } else if let Some(v) = part.strip_prefix("r=") {
                r_val = Some(v);
            }
        }
        if r_val != Some(self.full_nonce.as_str()) {
            return Err(auth_failed());
        }

        // Verify channel binding (`c=`)
        let c_decoded = B64
            .decode(c_val.ok_or_else(auth_failed)?)
            .map_err(|_| auth_failed())?;
        if self.use_plus {
            let token = self.channel_binding.ok_or_else(auth_failed)?;
            let mut expected = b"p=tls-server-end-point,,".to_vec();
            expected.extend_from_slice(&token);
            if c_decoded.ct_eq(&expected).unwrap_u8() != 1 {
                return Err(auth_failed());
            }
        } else if c_decoded.ct_eq(self.gs2_header.as_bytes()).unwrap_u8() != 1 {
            return Err(auth_failed());
        }

        let Some(verifier) = &self.verifier else {
            return Err(auth_failed());
        };

        let client_proof = B64.decode(proof_b64).map_err(|_| auth_failed())?;
        if client_proof.len() != 32 {
            return Err(auth_failed());
        }

        let auth_message = format!(
            "{},{},{}",
            self.client_first_bare, self.server_first, without_proof
        );
        let client_sig = hmac_sha256(&verifier.stored_key, auth_message.as_bytes());
        let mut client_key = [0u8; 32];
        for i in 0..32 {
            client_key[i] = client_proof[i] ^ client_sig[i];
        }
        let computed_stored: [u8; 32] = Sha256::digest(client_key).into();
        client_key.zeroize();

        if computed_stored.ct_eq(&verifier.stored_key).unwrap_u8() != 1 {
            return Err(auth_failed());
        }

        let server_sig = hmac_sha256(&verifier.server_key, auth_message.as_bytes());
        Ok(format!("v={}", B64.encode(server_sig)).into_bytes())
    }
}

fn auth_failed() -> WireError {
    WireError::ProtocolViolation {
        code: sqlstate::INVALID_PASSWORD,
        message: "password authentication failed".into(),
    }
}

fn split_gs2_header(msg: &str) -> Result<(&str, &str), WireError> {
    let idx = msg
        .find(",,")
        .ok_or_else(|| WireError::protocol("missing GS2 header in SCRAM client-first"))?;
    Ok((&msg[..idx + 2], &msg[idx + 2..]))
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

pub(crate) fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1_u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::SeededRng;

    fn build_sasl_initial(mech: &str, client_first: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(mech.as_bytes());
        out.push(0);
        out.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
        out.extend_from_slice(client_first.as_bytes());
        out
    }

    fn compute_client_final(
        password: &str,
        gs2: &str,
        cb_token: Option<&[u8]>,
        client_first_bare: &str,
        server_first: &str,
    ) -> String {
        let mut r = "";
        let mut s_b64 = "";
        let mut iter: u32 = 0;
        for part in server_first.split(',') {
            if let Some(v) = part.strip_prefix("r=") {
                r = v;
            } else if let Some(v) = part.strip_prefix("s=") {
                s_b64 = v;
            } else if let Some(v) = part.strip_prefix("i=") {
                iter = v.parse().unwrap();
            }
        }
        let salt = B64.decode(s_b64).unwrap();
        let salted = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iter);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();

        let mut c_raw = gs2.as_bytes().to_vec();
        if let Some(tok) = cb_token {
            c_raw.extend_from_slice(tok);
        }
        let without_proof = format!("c={},r={}", B64.encode(c_raw), r);
        let auth_msg = format!("{client_first_bare},{server_first},{without_proof}");
        let sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ sig[i];
        }
        format!("{without_proof},p={}", B64.encode(proof))
    }

    #[test]
    fn scram_sha256_happy_and_bad_password() {
        let v = ScramVerifier::from_password("s3cret", b"0123456789abcdef", 4096);
        let mut srv = ScramServer::new(v, None);
        assert_eq!(srv.advertised_mechanisms(), vec!["SCRAM-SHA-256"]);

        let mut rng = SeededRng::new(7);
        let bare = "n=alice,r=clientnonce123";
        let sf = srv
            .handle_client_first(&build_sasl_initial("SCRAM-SHA-256", &format!("n,,{bare}")), &mut rng)
            .unwrap();
        let sf_str = std::str::from_utf8(&sf).unwrap();

        let cf_ok = compute_client_final("s3cret", "n,,", None, bare, sf_str);
        let final_msg = srv.handle_client_final(cf_ok.as_bytes()).unwrap();
        assert!(std::str::from_utf8(&final_msg).unwrap().starts_with("v="));

        let cf_bad = compute_client_final("wrong", "n,,", None, bare, sf_str);
        assert_eq!(
            srv.handle_client_final(cf_bad.as_bytes()).unwrap_err().sqlstate(),
            "28P01"
        );
    }

    #[test]
    fn scram_sha256_plus_channel_binding_and_mismatch() {
        let token = [0x42u8; 32];
        let v = ScramVerifier::from_password("pw", b"saltsaltsaltsalt", 4096);
        let mut srv = ScramServer::new(v, Some(token));
        assert_eq!(
            srv.advertised_mechanisms(),
            vec!["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]
        );

        let mut rng = SeededRng::new(9);
        let bare = "n=bob,r=nonce999";
        let gs2 = "p=tls-server-end-point,,";
        let sf = srv
            .handle_client_first(
                &build_sasl_initial("SCRAM-SHA-256-PLUS", &format!("{gs2}{bare}")),
                &mut rng,
            )
            .unwrap();
        let sf_str = std::str::from_utf8(&sf).unwrap();

        let cf_ok = compute_client_final("pw", gs2, Some(&token), bare, sf_str);
        assert!(srv.handle_client_final(cf_ok.as_bytes()).is_ok());

        let wrong_token = [0x99u8; 32];
        let cf_bad_cb = compute_client_final("pw", gs2, Some(&wrong_token), bare, sf_str);
        assert_eq!(
            srv.handle_client_final(cf_bad_cb.as_bytes()).unwrap_err().sqlstate(),
            "28P01"
        );

        // RFC 5802 §6 downgrade protection: `y,,` with SCRAM-SHA-256 when PLUS is available -> 28P01
        let v2 = ScramVerifier::from_password("pw", b"saltsaltsaltsalt", 4096);
        let mut srv2 = ScramServer::new(v2, Some(token));
        assert_eq!(
            srv2.handle_client_first(
                &build_sasl_initial("SCRAM-SHA-256", "y,,n=bob,r=nonce999"),
                &mut rng,
            )
            .unwrap_err()
            .sqlstate(),
            "28P01"
        );
    }

    #[test]
    fn dummy_scram_challenges_then_returns_28p01() {
        let mut srv = ScramServer::dummy(None);
        let mut rng = SeededRng::new(1);
        let bare = "n=ghost,r=abc";
        let sf = srv
            .handle_client_first(&build_sasl_initial("SCRAM-SHA-256", &format!("n,,{bare}")), &mut rng)
            .unwrap();
        let sf_str = std::str::from_utf8(&sf).unwrap();
        let cf = compute_client_final("anything", "n,,", None, bare, sf_str);
        assert_eq!(
            srv.handle_client_final(cf.as_bytes()).unwrap_err().sqlstate(),
            "28P01"
        );
    }
}
