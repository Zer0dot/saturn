//! Codex sign-in helpers and random tokens shared with GitHub.

use super::AppState;
use crate::db;
use crate::events::{self, SystemEvent};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// A login the user walks away from expires.
pub(crate) const LOGIN_TTL: Duration = Duration::from_secs(600);

/// 32 random bytes, base64url-encoded: PKCE verifiers and CSRF nonces.
pub(crate) fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// One PKCE login attempt; the verifier goes only to the token endpoint.
pub(crate) struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub(crate) fn new_pkce() -> Pkce {
    let verifier = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

/// An in-flight login: its CSRF state and the PKCE verifier it pairs with.
pub(crate) struct PendingLogin {
    pub state: String,
    pub verifier: String,
    pub started: Instant,
}

impl PendingLogin {
    pub fn new(state: String, verifier: String) -> Self {
        Self {
            state,
            verifier,
            started: Instant::now(),
        }
    }

    pub fn is_live(&self) -> bool {
        self.started.elapsed() < LOGIN_TTL
    }
}

/// Takes the login iff `state` matches and it has not expired. Constant-time
/// compare: `state` is attacker-supplied.
pub(crate) fn take_matching(slot: &mut Option<PendingLogin>, state: &str) -> Option<PendingLogin> {
    let matches = slot
        .as_ref()
        .is_some_and(|p| p.is_live() && bool::from(p.state.as_bytes().ct_eq(state.as_bytes())));
    if matches {
        slot.take()
    } else {
        None
    }
}

/// Republishes the override map after a managed catalog write; listeners and
/// tiers only move when the catalog actually `changed`.
pub(crate) async fn publish_models(state: &AppState, changed: bool) -> Result<(), sqlx::Error> {
    super::custom_providers::rebuild_and_swap(state).await?;
    if changed {
        events::emit(
            &state.events,
            SystemEvent::ModelsUpdated {
                provider: "custom".to_string(),
            },
        );
        super::heal_broken_tiers(state).await;
    }
    Ok(())
}

/// Runs `refresh` under the cross-runtime refresh lease named `name`;
/// `Ok(false)` when another runtime holds it. The rotating refresh token
/// must be re-read inside `refresh`, under the lease.
pub(crate) async fn with_refresh_lease<F>(
    pool: &db::SqlitePool,
    name: &'static str,
    refresh: F,
) -> Result<bool, sqlx::Error>
where
    F: std::future::Future<Output = Result<bool, sqlx::Error>>,
{
    let Some(lease) = db::user_store::acquire_refresh_lease(pool, name).await? else {
        return Ok(false);
    };
    let refreshed = refresh.await;
    lease.release().await;
    refreshed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_the_sha256_of_the_verifier() {
        let pkce = new_pkce();
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected);
        assert_ne!(pkce.verifier, pkce.challenge);
    }

    #[test]
    fn random_tokens_do_not_repeat() {
        assert_ne!(new_pkce().verifier, new_pkce().verifier);
        assert_ne!(random_token(), random_token());
    }
}
