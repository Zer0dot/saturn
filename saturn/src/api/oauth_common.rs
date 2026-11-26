//! Pieces shared by the managed sign-in flows (Codex, Claude) and the GitHub
//! install flow: random tokens, PKCE, the pending-login slot, and the tail
//! every managed-catalog change runs.

use super::AppState;
use crate::db;
use crate::events::{self, SystemEvent};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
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

/// A single pending-login slot; a second `start` replaces the first.
#[derive(Clone, Default)]
pub(crate) struct PendingSlot(Arc<Mutex<Option<PendingLogin>>>);

impl PendingSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<PendingLogin>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn put(&self, login: PendingLogin) {
        *self.lock() = Some(login);
    }

    pub fn clear(&self) {
        *self.lock() = None;
    }

    pub fn take_matching(&self, state: &str) -> Option<PendingLogin> {
        take_matching(&mut self.lock(), state)
    }

    /// Whether a live login is parked; drops an expired one.
    pub fn has_live(&self) -> bool {
        let mut slot = self.lock();
        if slot.as_ref().is_some_and(|p| !p.is_live()) {
            *slot = None;
        }
        slot.is_some()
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

    fn pending(state: &str) -> PendingLogin {
        PendingLogin::new(state.into(), "private".into())
    }

    #[test]
    fn state_is_exact_one_shot_expiring_and_replaceable() {
        let slot = PendingSlot::default();
        slot.put(pending("first"));
        assert!(slot.take_matching("First").is_none());
        slot.put(pending("second"));
        assert!(slot.take_matching("first").is_none());
        assert!(slot.take_matching("second").is_some());
        assert!(slot.take_matching("second").is_none());
        let mut expired = pending("expired");
        expired.started = Instant::now() - LOGIN_TTL;
        slot.put(expired);
        assert!(slot.take_matching("expired").is_none());
        assert!(!slot.has_live());
        slot.put(pending("logout"));
        slot.clear();
        assert!(slot.take_matching("logout").is_none());
    }
}
