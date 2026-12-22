//! Credential storage primitives: ChaCha20-Poly1305, random 12-byte nonce
//! prepended to ciphertext+tag as one BLOB, key = SHA-256 of the configured
//! secret. Plaintext is never serialized or returned in API responses — it
//! lives only on the stack of `decrypt` callers.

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

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("encrypted blob too short: expected at least 12 bytes, got {0}")]
    BlobTooShort(usize),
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
/// OAuth is excluded: it needs its own flow (callback, signed state, refresh).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    None,
    Bearer,
    /// `Authorization: Bot <token>` (Discord-style).
    Bot,
    ApiKey,
    Basic,
}

/// Applies a decrypted credential; the plaintext is never returned or logged.
/// `Basic` expects `"user:password"`, else a user with no password.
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

    #[test]
    fn apply_auth_writes_each_kind_prefix_on_the_built_request() {
        let token = "MTIzNDU2Nzg5MA.GabCdE.fakeDiscordToken";
        for (kind, value, want) in [
            (AuthKind::Bot, Some(token), Some(format!("Bot {token}"))),
            (
                AuthKind::Bearer,
                Some("sk-token"),
                Some("Bearer sk-token".into()),
            ),
            (AuthKind::Bot, None, None),
        ] {
            let builder = reqwest::Client::new().get("http://example.com/x");
            let req = apply_auth(builder, kind, value).build().unwrap();
            let header = req.headers().get("authorization");
            let header = header.map(|h| h.to_str().unwrap().to_string());
            assert_eq!(header, want, "{kind:?} {value:?}");
        }
    }
}
