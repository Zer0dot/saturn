use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

/// Derived signing key for verifying AMS session cookies.
pub struct SessionSecret {
    key: [u8; 32],
}

impl SessionSecret {
    /// Derive the signing key from `AMS_SESSION__SECRET` (double underscore).
    ///
    /// Matches AMS's key derivation: SHA-512 hash the raw secret string,
    /// take the first 32 bytes as the HMAC-SHA256 signing key.
    ///
    /// Panics if the env var is missing or shorter than 32 characters.
    pub fn from_env() -> Self {
        let raw = std::env::var("AMS_SESSION__SECRET")
            .expect("AMS_SESSION__SECRET must be set (shared with AMS for cookie verification)");
        assert!(
            raw.len() >= 32,
            "AMS_SESSION__SECRET must be at least 32 characters"
        );
        let hash = Sha512::digest(raw.as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&hash[..32]);
        Self { key }
    }

    /// Verify an `ams_session` cookie value.
    ///
    /// Cookie wire format:
    ///   `<base64_standard(hmac_sha256_digest)><plaintext_user_id>`
    ///
    /// The first 44 characters are the base64-standard-with-padding encoding
    /// of the 32-byte HMAC-SHA256 digest. Everything after is the plaintext
    /// user_id (a UUID string).
    ///
    /// Returns `Some(user_id)` if the signature is valid, `None` otherwise.
    pub fn verify(&self, cookie_value: &str) -> Option<String> {
        if cookie_value.len() <= 44 {
            return None;
        }
        let (digest_b64, user_id) = cookie_value.split_at(44);
        if user_id.is_empty() {
            return None;
        }

        let digest = base64::engine::general_purpose::STANDARD
            .decode(digest_b64)
            .ok()?;
        if digest.len() != 32 {
            return None;
        }

        let mut mac =
            HmacSha256::new_from_slice(&self.key).expect("HMAC key length is always 32 bytes");
        mac.update(user_id.as_bytes());
        let expected = mac.finalize().into_bytes();

        if expected.ct_eq(&digest).into() {
            Some(user_id.to_string())
        } else {
            None
        }
    }
}

/// Extract the `ams_session` cookie value from request headers.
/// Percent-decodes the value since browsers / HTTP clients may encode
/// characters like `=` (`%3D`) and `+` (`%2B`) in cookie values.
pub fn extract_session_cookie(headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie_header = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    for pair in cookie_header.split("; ") {
        if let Some(value) = pair.strip_prefix("ams_session=") {
            if !value.is_empty() {
                return Some(percent_decode(value));
            }
        }
    }
    None
}

/// Minimal percent-decoding for cookie values (e.g. `%3D` → `=`).
///
/// Hand-rolled rather than pulling in the `percent_encoding` crate — it's
/// ~25 lines for the only place we need it, and the dep tree is already large.
///
/// Malformed `%HH` sequences pass through unchanged (the literal `%` plus
/// whatever followed it). This is intentional: the decoded value is fed
/// straight into HMAC verification, which will reject any garbled cookie.
/// A silent fallback here is safe — auth fails closed downstream.
fn percent_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            let hi = chars.next();
            let lo = chars.next();
            if let (Some(h), Some(l)) = (hi, lo) {
                if let Ok(byte) = u8::from_str_radix(&format!("{h}{l}"), 16) {
                    out.push(byte as char);
                    continue;
                }
                // Malformed — emit as-is
                out.push('%');
                out.push(h);
                out.push(l);
            } else {
                out.push('%');
            }
        } else {
            out.push(c);
        }
    }
    out
}
