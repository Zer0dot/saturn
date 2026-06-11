//! Credential storage primitives.
//!
//! Encryption: ChaCha20-Poly1305 (RustCrypto) with a random 12-byte nonce per
//! encrypt. The nonce is prepended to the ciphertext+tag and stored as a
//! single BLOB. Encryption key is derived from a configured secret string via
//! SHA-256 (mirrors the SHA-512 derivation used for the session cookie).
//!
//! The plaintext value is never serialized, never returned in API responses,
//! and lives only on the stack of `decrypt` callers.

use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    ChaCha20Poly1305, Key, Nonce,
};
use sha2::{Digest, Sha256};

/// Symmetric key for credential encryption. Derived from the configured
/// `SATURN_CREDENTIALS__KEY` secret; never the raw secret bytes.
#[derive(Clone)]
pub struct CredentialKey(Key);

impl CredentialKey {
    /// Derive from a secret string. Caller is responsible for length validation
    /// (≥32 chars enforced at startup in `main.rs`); this constructor accepts
    /// any input and SHA-256-hashes it to 32 bytes.
    // SHA-256, not a KDF: the input is already a high-entropy operator-supplied
    // secret (≥32 bytes enforced at startup), not a user password. Stretching
    // wouldn't add security; we just need a 32-byte key for ChaCha20-Poly1305.
    pub fn from_secret(secret: &str) -> Self {
        let digest = Sha256::digest(secret.as_bytes());
        Self(*Key::from_slice(&digest))
    }
}

impl std::fmt::Debug for CredentialKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CredentialKey").field(&"[REDACTED]").finish()
    }
}

/// Errors from credential decryption. Encryption is infallible given a valid
/// key (random nonce + AEAD; failures here would indicate a bug in the
/// underlying crypto crate, not user input).
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    /// Stored blob is shorter than the nonce prefix (12 bytes). Indicates DB
    /// corruption or wrong-format input.
    #[error("encrypted blob too short: expected at least 12 bytes, got {0}")]
    BlobTooShort(usize),
    /// Authentication tag verification failed. Indicates either a tampered
    /// blob or decryption with the wrong key.
    #[error("authentication failed: ciphertext tampered or wrong key")]
    AuthFailed,
}

/// Encrypt a plaintext credential value. Returns `[nonce(12 bytes)][ciphertext + 16-byte tag]`.
pub fn encrypt(key: &CredentialKey, plaintext: &str) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(&key.0);
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let mut ciphertext = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .expect("ChaCha20-Poly1305 encryption is infallible with random nonce");
    let mut out = Vec::with_capacity(nonce.len() + ciphertext.len());
    out.extend_from_slice(&nonce);
    out.append(&mut ciphertext);
    out
}

/// Decrypt a credential blob produced by `encrypt`.
pub fn decrypt(key: &CredentialKey, blob: &[u8]) -> Result<String, CryptoError> {
    if blob.len() < 12 {
        return Err(CryptoError::BlobTooShort(blob.len()));
    }
    let (nonce_bytes, ciphertext) = blob.split_at(12);
    let cipher = ChaCha20Poly1305::new(&key.0);
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| CryptoError::AuthFailed)?;
    String::from_utf8(plaintext).map_err(|_| CryptoError::AuthFailed)
}

/// HTTP authentication scheme for an integration. Used by `apply_auth` to
/// shape outgoing requests with a credential value.
///
/// `OAuth` deliberately excluded — it's a separate flow (callback URL, signed
/// state cookie, token refresh); see the GitHub OAuth backend in
/// `src/api/auth_github.rs` for the template if/when added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    None,
    Bearer,
    /// `Authorization: Bot <token>`. Used by Discord and a few other
    /// bot-style APIs. Same shape as Bearer; only the literal prefix
    /// differs.
    Bot,
    ApiKey,
    Basic,
}

/// Apply a decrypted credential value to a `reqwest::RequestBuilder`. The
/// plaintext lives only on this function's stack — never returned or logged.
///
/// - `None`: returns the builder unchanged.
/// - `Bearer`: `Authorization: Bearer <value>`.
/// - `Bot`: `Authorization: Bot <value>`. (Discord and similar bot APIs.)
/// - `ApiKey`: `Authorization: <value>`. **TODO:** some APIs want a custom
///   header name (e.g., `X-Api-Key`); add a configurable header_name field
///   on `HttpIntegrationConfig` if real integrations need it.
/// - `Basic`: requires `value` formatted as `"user:password"`. Uses
///   `reqwest::RequestBuilder::basic_auth`.
pub fn apply_auth(
    builder: reqwest::RequestBuilder,
    kind: AuthKind,
    value: Option<&str>,
) -> reqwest::RequestBuilder {
    match (kind, value) {
        (AuthKind::None, _) | (_, None) => builder,
        (AuthKind::Bearer, Some(v)) => builder.bearer_auth(v),
        (AuthKind::Bot, Some(v)) => builder.header("Authorization", format!("Bot {}", v)),
        (AuthKind::ApiKey, Some(v)) => builder.header("Authorization", v),
        (AuthKind::Basic, Some(v)) => match v.split_once(':') {
            Some((user, pass)) => builder.basic_auth(user, Some(pass)),
            None => builder.basic_auth(v, None::<&str>),
        },
    }
}

#[cfg(test)]
mod auth_kind_tests {
    use super::*;

    /// `Authorization: Bot <token>` (Discord-style). Behavioral: build a real
    /// `reqwest::Request`, inspect the literal header value the wire sees.
    #[test]
    fn apply_auth_bot_writes_authorization_bot_header() {
        let client = reqwest::Client::new();
        let builder = client.get("http://example.com/x");
        let builder = apply_auth(
            builder,
            AuthKind::Bot,
            Some("MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken"),
        );
        let req = builder.build().expect("build request");
        let header = req
            .headers()
            .get("authorization")
            .expect("Authorization header set")
            .to_str()
            .expect("header is ascii");
        assert_eq!(header, "Bot MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken");
    }

    /// Regression on the existing Bearer arm — `Bot` must NOT bleed into the
    /// Bearer prefix and vice versa.
    #[test]
    fn apply_auth_bearer_still_writes_bearer_prefix() {
        let client = reqwest::Client::new();
        let builder = client.get("http://example.com/x");
        let builder = apply_auth(builder, AuthKind::Bearer, Some("sk-token"));
        let req = builder.build().expect("build request");
        let header = req
            .headers()
            .get("authorization")
            .expect("Authorization header set")
            .to_str()
            .expect("header is ascii");
        assert_eq!(header, "Bearer sk-token");
    }

    /// `Bot` with `None` value is a no-op (matches the per-kind contract that
    /// no value means no header set — same as Bearer).
    #[test]
    fn apply_auth_bot_with_no_value_is_noop() {
        let client = reqwest::Client::new();
        let builder = client.get("http://example.com/x");
        let builder = apply_auth(builder, AuthKind::Bot, None);
        let req = builder.build().expect("build request");
        assert!(req.headers().get("authorization").is_none());
    }
}
