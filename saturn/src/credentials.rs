//! Credential storage primitives.
//!
//! ChaCha20-Poly1305; random 12-byte nonce prepended to ciphertext+tag as one
//! BLOB. Key = SHA-256 of the configured secret (mirrors the session cookie's
//! SHA-512 derivation).
//!
//! Plaintext is never serialized or returned in API responses — it lives only
//! on the stack of `decrypt` callers.

use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    ChaCha20Poly1305, Key, Nonce,
};
use sha2::{Digest, Sha256};

/// Symmetric key derived from `SATURN_CREDENTIALS__KEY`; never the raw secret bytes.
#[derive(Clone)]
pub struct CredentialKey(Key);

impl CredentialKey {
    /// Derives a 32-byte key via SHA-256 (not a KDF — the secret is already
    /// high-entropy, ≥32 bytes enforced at startup in `main.rs`, not a password).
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

/// Errors from credential decryption; encryption is infallible given a valid
/// key (a failure here would mean a bug in the crypto crate, not bad input).
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    /// Blob shorter than the 12-byte nonce prefix — DB corruption or wrong format.
    #[error("encrypted blob too short: expected at least 12 bytes, got {0}")]
    BlobTooShort(usize),
    /// AEAD tag check failed — tampered blob or wrong key.
    #[error("authentication failed: ciphertext tampered or wrong key")]
    AuthFailed,
}

/// Encrypts plaintext; returns `[nonce(12B)][ciphertext + 16B tag]`.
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

/// HTTP auth scheme for an integration; shapes outgoing requests via `apply_auth`.
///
/// `OAuth` is deliberately excluded — it needs a separate flow (callback URL,
/// signed state cookie, refresh); see `src/api/auth_github.rs` for the shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    None,
    Bearer,
    /// `Authorization: Bot <token>` (Discord-style); same shape as Bearer, diff prefix.
    Bot,
    ApiKey,
    Basic,
}

/// Applies a decrypted credential to a `reqwest::RequestBuilder`; the plaintext
/// lives only on this stack — never returned or logged.
///
/// `None`/no value: unchanged. `Bearer`: `Authorization: Bearer <v>`. `Bot`:
/// `Authorization: Bot <v>` (Discord-style). `ApiKey`: `Authorization: <v>`.
/// `Basic`: expects `"user:password"`, else user with no password.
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

    /// Locks `Authorization: Bot <token>` (Discord-style) on the real built request.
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

    /// Regression: `Bot` must not bleed into the Bearer prefix or vice versa.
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

    /// `Bot` + `None` is a no-op, matching every kind's no-value contract.
    #[test]
    fn apply_auth_bot_with_no_value_is_noop() {
        let client = reqwest::Client::new();
        let builder = client.get("http://example.com/x");
        let builder = apply_auth(builder, AuthKind::Bot, None);
        let req = builder.build().expect("build request");
        assert!(req.headers().get("authorization").is_none());
    }
}
