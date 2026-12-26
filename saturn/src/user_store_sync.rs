//! Keeps a runtime's in-memory credential state current with the shared user
//! store. Provider keys and the model-override map are held decrypted because
//! the genai resolver reads them synchronously; another canvas runtime can
//! change those rows, so each API request and dispatched turn compares the
//! store's generation counter (one indexed read) and reloads on a change.
//! GitHub and web-search state is read on use; only GitHub snapshots drop here.

use crate::api::{auth_codex, AppState};
use crate::db;
use crate::model_discovery::DISCOVERY_PROVIDERS;
use crate::provider_keys::ProviderName;
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

struct Inner {
    /// Its own `user_store` is [`UserStoreSync::disabled`], or this would leak.
    state: AppState,
    /// Generation the in-memory state was last loaded at.
    seen: AtomicI64,
    /// Held by a reload: providers whose new key still needs a listing.
    unlisted: tokio::sync::Mutex<HashSet<ProviderName>>,
}

/// Handle shared by the API and the dispatcher. Inert for a runtime without
/// a user store: its own writes already update the in-memory state.
#[derive(Clone, Default)]
pub struct UserStoreSync(Option<Arc<Inner>>);

impl UserStoreSync {
    /// No user store attached; `refresh` does nothing.
    pub fn disabled() -> Self {
        Self(None)
    }

    /// Tracks the store attached to `state.pool`; [`Self::disabled`] when it
    /// has none. The first `refresh` always reloads, so nothing written between
    /// the boot-time load and this call is missed.
    pub async fn for_state(state: &AppState) -> Result<Self, sqlx::Error> {
        if !db::user_store::is_attached(&state.pool).await? {
            return Ok(Self::disabled());
        }
        Ok(Self(Some(Arc::new(Inner {
            state: AppState {
                user_store: Self::disabled(),
                ..state.clone()
            },
            seen: AtomicI64::new(i64::MIN),
            unlisted: Default::default(),
        }))))
    }

    /// Reloads the in-memory state if any runtime wrote the user store since
    /// the last load. Failures keep the current state and retry next call.
    pub async fn refresh(&self) {
        let Some(inner) = &self.0 else { return };
        if let Err(error) = inner.clone().refresh().await {
            tracing::warn!(%error, "user store refresh failed; keeping current credential state");
        }
    }

    /// Has the ChatGPT token that Codex refused renewed, unless some runtime
    /// already did, and loads the result.
    pub(crate) async fn renew_codex_token(&self, refused: String) {
        let Some(inner) = self.0.clone() else { return };
        let sync = self.clone();
        // A stopped turn must not drop a refresh token the issuer just rotated.
        let renewal = tokio::spawn(async move {
            if let Err(error) = auth_codex::renew_refused(&inner.state, &refused).await {
                tracing::warn!(%error, "codex token renewal failed");
            }
            sync.refresh().await;
        });
        let _ = renewal.await;
    }
}

impl Inner {
    async fn refresh(self: Arc<Self>) -> Result<(), sqlx::Error> {
        let generation = db::user_store::generation(&self.state.pool).await?;
        if generation == self.seen.load(Ordering::Acquire) {
            return Ok(());
        }
        // A dropped request must not part new keys from their heal.
        tokio::spawn(async move { self.reload().await })
            .await
            .expect("user store reload panicked")
    }

    async fn reload(&self) -> Result<(), sqlx::Error> {
        let state = &self.state;
        let mut unlisted = self.unlisted.lock().await;
        // Read the generation before the rows: a write landing mid-reload
        // leaves `seen` behind it, so the next call reloads again.
        let generation = db::user_store::generation(&state.pool).await?;
        if generation == self.seen.load(Ordering::Acquire) {
            return Ok(());
        }
        let keys = db::get_system_provider_keys(&state.pool, &state.credential_key).await?;
        let before = {
            let mut live = state
                .provider_keys
                .write()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *live, keys.clone())
        };
        // Kept across a failure: the next reload finds the keys unchanged.
        let changed = |provider: &ProviderName| keys.get(*provider) != before.get(*provider);
        unlisted.extend(DISCOVERY_PROVIDERS.iter().copied().filter(changed));
        // A heal, also the one after a listing, must see who owns each name.
        crate::api::oauth_common::publish_models(state, false).await?;
        crate::api::heal_broken_tiers(state).await;
        for provider in unlisted.drain() {
            crate::api::refresh_model_listing(state, provider);
        }
        state.github_reconcile.invalidate().await;
        state.github_pat_reconcile.invalidate().await;
        self.seen.store(generation, Ordering::Release);
        Ok(())
    }
}
