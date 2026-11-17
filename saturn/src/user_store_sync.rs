//! Keeps a runtime's in-memory credential state current with the shared user
//! store.
//!
//! Provider keys and the model-override map (custom providers, Claude/Codex
//! sign-ins) are held decrypted in memory because the genai resolver reads
//! them synchronously. Another canvas runtime can change the rows behind
//! them, so each API request and each dispatched turn first compares the
//! store's generation counter — one indexed read — and reloads on a change.
//! GitHub and web-search state is read from the database on use; only the
//! GitHub status snapshots are dropped here.

use crate::config::{Config, ModelOverridesMap};
use crate::credentials::CredentialKey;
use crate::db::{self, SqlitePool};
use crate::github_reconcile::{PatReconcileCache, ReconcileCache};
use crate::provider_keys::ProviderKeys;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

struct Inner {
    pool: SqlitePool,
    credential_key: Arc<CredentialKey>,
    config: Arc<Config>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
    models_overrides: Arc<RwLock<ModelOverridesMap>>,
    github_reconcile: ReconcileCache,
    github_pat_reconcile: PatReconcileCache,
    /// Reconciles this canvas's managed model limits on reload.
    /// Generation the in-memory state was last loaded at.
    seen: AtomicI64,
    reload: tokio::sync::Mutex<()>,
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

    /// Tracks the store attached to `pool`; [`Self::disabled`] when it has
    /// none. The first `refresh` always reloads, so nothing written between
    /// the boot-time load and this call is missed.
    pub async fn for_pool(
        pool: &SqlitePool,
        credential_key: &Arc<CredentialKey>,
        config: &Arc<Config>,
        provider_keys: &Arc<RwLock<ProviderKeys>>,
        models_overrides: &Arc<RwLock<ModelOverridesMap>>,
        github_reconcile: &ReconcileCache,
        github_pat_reconcile: &PatReconcileCache,
    ) -> Result<Self, sqlx::Error> {
        if !db::user_store::is_attached(pool).await? {
            return Ok(Self::disabled());
        }
        Ok(Self(Some(Arc::new(Inner {
            pool: pool.clone(),
            credential_key: credential_key.clone(),
            config: config.clone(),
            provider_keys: provider_keys.clone(),
            models_overrides: models_overrides.clone(),
            github_reconcile: github_reconcile.clone(),
            github_pat_reconcile: github_pat_reconcile.clone(),
            seen: AtomicI64::new(i64::MIN),
            reload: tokio::sync::Mutex::new(()),
        }))))
    }

    /// Reloads the in-memory state if any runtime wrote the user store since
    /// the last load. Failures keep the current state and retry next call.
    pub async fn refresh(&self) {
        let Some(inner) = &self.0 else { return };
        if let Err(error) = inner.refresh().await {
            tracing::warn!(%error, "user store refresh failed; keeping current credential state");
        }
    }
}

impl Inner {
    async fn refresh(&self) -> Result<(), sqlx::Error> {
        if db::user_store::generation(&self.pool).await? == self.seen.load(Ordering::Acquire) {
            return Ok(());
        }
        let _reload = self.reload.lock().await;
        // Read the generation before the rows: a write landing mid-reload
        // leaves `seen` behind it, so the next call reloads again.
        let generation = db::user_store::generation(&self.pool).await?;
        if generation == self.seen.load(Ordering::Acquire) {
            return Ok(());
        }
        let claude_login = self
            .claude_login
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // Before the rebuild, so a turn dispatched after this reload sees
        // the limits of the catalog it dispatches against.
        let keys = db::get_system_provider_keys(&self.pool, &self.credential_key).await?;
        *self
            .provider_keys
            .write()
            .unwrap_or_else(|p| p.into_inner()) = keys;
        crate::api::custom_providers::rebuild_overrides(
            &self.pool,
            &self.credential_key,
            &self.config,
            &self.models_overrides,
        )
        .await?;
        self.github_reconcile.invalidate().await;
        self.github_pat_reconcile.invalidate().await;
        self.seen.store(generation, Ordering::Release);
        Ok(())
    }
}
