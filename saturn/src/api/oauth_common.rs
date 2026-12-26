//! Codex sign-in helpers and random tokens shared with GitHub.

use super::AppState;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::interrupt::{self, InterruptCause};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// A login the user walks away from expires.
pub(crate) const LOGIN_TTL: Duration = Duration::from_secs(600);
/// How often a refresh lease that another runtime holds is asked for.
const LEASE_POLL: Duration = Duration::from_millis(100);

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

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier))
}

pub(crate) fn new_pkce() -> Pkce {
    let verifier = random_token();
    let challenge = pkce_challenge(&verifier);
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

/// Publishes the stored providers: settles this canvas's pins, interrupts the
/// turns that started on old ones and swaps the resolver's map. Listeners and
/// tiers move only if the caller's write `changed` something or a name did.
pub(crate) async fn publish_models(state: &AppState, changed: bool) -> Result<(), sqlx::Error> {
    let state = state.clone();
    let publish = async move {
        // A turn started meanwhile could hold the old pins or tiers.
        let scan_gate = state.dispatcher_control.lock().unwrap().scan_gate.clone();
        let _no_scans = scan_gate.lock().await;
        let (overrides, settled) =
            db::settle_model_overrides(&state.pool, &state.credential_key, &state.config).await?;
        // Every turn hands the tiers it started with to its children and judges.
        let in_use = settled.judge_repinned || {
            let tiers = super::read(&state.tiers);
            let tiers = [&tiers.cheap, &tiers.normal, &tiers.powerful];
            tiers.iter().any(|name| settled.rerouted.contains(*name))
        };
        {
            // Held across the signals: no turn reaches a name's new owner first.
            let mut live = super::write(&state.models_overrides);
            let restart = Some(InterruptCause::ModelChanged);
            interrupt::signal_turns(&state.interrupt_map, |model| match model {
                Some(name) if settled.released.contains(name) => Some(InterruptCause::OperatorStop),
                Some(name) if settled.rerouted.contains(name) => restart,
                None if settled.changed => restart,
                _ if in_use => restart,
                _ => None,
            });
            *live = overrides;
        }
        for (id, title) in settled.repinned {
            events::emit(&state.events, SystemEvent::AgentUpdated { id, title });
        }
        if settled.changed || changed {
            let provider = "custom".to_string();
            events::emit(&state.events, SystemEvent::ModelsUpdated { provider });
            super::heal_broken_tiers(&state).await;
        }
        Ok(())
    };
    // A dropped request must not part the settled pins from the interrupts.
    tokio::spawn(publish)
        .await
        .expect("publish_models panicked")
}

/// Runs `refresh` under the cross-runtime refresh lease named `name`;
/// `Ok(false)` when another runtime holds it for all of `patience`. The
/// rotating refresh token must be re-read inside `refresh`, under the lease.
pub(crate) async fn with_refresh_lease<F>(
    pool: &db::SqlitePool,
    name: &'static str,
    patience: Duration,
    refresh: F,
) -> Result<bool, sqlx::Error>
where
    F: std::future::Future<Output = Result<bool, sqlx::Error>>,
{
    let asked = Instant::now();
    let lease = loop {
        match db::user_store::acquire_refresh_lease(pool, name).await? {
            Some(lease) => break lease,
            None if asked.elapsed() >= patience => return Ok(false),
            None => tokio::time::sleep(LEASE_POLL).await,
        }
    };
    let refreshed = refresh.await;
    lease.release().await;
    refreshed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_the_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let (a, b) = (new_pkce(), new_pkce());
        assert_eq!(a.challenge, pkce_challenge(&a.verifier));
        assert_ne!(a.verifier, b.verifier);
    }
}
