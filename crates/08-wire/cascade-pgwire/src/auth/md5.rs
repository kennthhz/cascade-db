//! Legacy PostgreSQL MD5 password authentication (constant-time, injected `WireRng`).

use md5::{Digest, Md5};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    WireRng,
    error::{WireError, sqlstate},
};

/// Server-side MD5 authentication challenge (zeroized on drop).
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Md5Auth {
    salt: [u8; 4],
}

impl Md5Auth {
    pub fn new(rng: &mut dyn WireRng) -> Self {
        let mut salt = [0u8; 4];
        rng.fill_bytes(&mut salt);
        Self { salt }
    }

    pub fn salt(&self) -> [u8; 4] {
        self.salt
    }

    /// Computes the stored MD5 verifier (`"md5" + hex(md5(password || user))`).
    pub fn compute_verifier(user: &str, password: &str) -> String {
        let mut h = Md5::new();
        h.update(password.as_bytes());
        h.update(user.as_bytes());
        format!("md5{}", hex_lower(&h.finalize()))
    }

    /// Verifies the client's `PasswordMessage` payload against `stored_verifier`
    /// (`"md5" + 32 hex chars`) in constant time.
    pub fn verify(&self, client_payload: &[u8], stored_verifier: &str) -> Result<(), WireError> {
        let inner_hex = stored_verifier.strip_prefix("md5").ok_or_else(auth_failed)?;
        let mut h = Md5::new();
        h.update(inner_hex.as_bytes());
        h.update(self.salt);
        let expected = format!("md5{}\0", hex_lower(&h.finalize()));
        if client_payload.ct_eq(expected.as_bytes()).unwrap_u8() == 1 {
            Ok(())
        } else {
            Err(auth_failed())
        }
    }
}

fn auth_failed() -> WireError {
    WireError::ProtocolViolation {
        code: sqlstate::INVALID_PASSWORD,
        message: "password authentication failed".into(),
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::SeededRng;

    #[test]
    fn md5_auth_happy_and_bad_password() {
        let mut rng = SeededRng::new(123);
        let auth = Md5Auth::new(&mut rng);
        let stored = Md5Auth::compute_verifier("alice", "pw123");

        let mut h = Md5::new();
        h.update(stored.strip_prefix("md5").unwrap().as_bytes());
        h.update(auth.salt());
        let client_resp = format!("md5{}\0", hex_lower(&h.finalize()));

        assert!(auth.verify(client_resp.as_bytes(), &stored).is_ok());
        assert_eq!(
            auth.verify(b"md5deadbeef\0", &stored).unwrap_err().sqlstate(),
            "28P01"
        );
    }
}
