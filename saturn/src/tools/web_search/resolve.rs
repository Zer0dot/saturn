//! Resolves the effective web-search provider + key from DB settings with
//! config/env fallback. DB keys win over config keys for the same provider.

use super::types::SearchProvider;
use crate::config::WebSearchConfig;
use crate::credentials::CredentialKey;
use crate::db;
use sqlx::SqlitePool;
use tracing::warn;

/// One provider's resolved key state. Holds the plaintext key server-side
/// only — never derives Debug/Serialize.
pub struct ProviderKeyState {
    pub provider: SearchProvider,
    /// Effective key: DB row if present, else non-empty config/env key.
    pub key: Option<String>,
    /// True iff a DB row exists; config/env keys aren't API-removable.
    pub removable: bool,
}

/// Per-provider key state (in `SearchProvider::all()` order) + the effective
/// selection.
pub struct WebSearchState {
    pub providers: Vec<ProviderKeyState>,
    pub selected: Option<SearchProvider>,
}

impl WebSearchState {
    /// The dispatchable (provider, key) pair, if any provider has a key.
    pub fn active(&self) -> Option<(SearchProvider, &str)> {
        let selected = self.selected?;
        self.providers
            .iter()
            .find(|p| p.provider == selected)
            .and_then(|p| p.key.as_deref())
            .map(|key| (selected, key))
    }

    pub fn has_key(&self, provider: SearchProvider) -> bool {
        self.providers
            .iter()
            .any(|p| p.provider == provider && p.key.is_some())
    }
}

/// Selection precedence: stored setting → config `provider` → first keyed
/// provider — each candidate gated on actually having a key, so deleting the
/// selected provider's key falls back instead of erroring.
pub async fn resolve(
    pool: &SqlitePool,
    credential_key: &CredentialKey,
    cfg: &WebSearchConfig,
) -> Result<WebSearchState, sqlx::Error> {
    let providers: Vec<ProviderKeyState> = db::get_system_web_search_keys(pool, credential_key)
        .await?
        .into_iter()
        .map(|(provider, stored)| {
            // Removable = a row exists, even undecryptable — DELETE clears it.
            let removable = stored.present;
            let key = stored.plaintext.or_else(|| {
                cfg.keys
                    .get(provider.as_str())
                    .filter(|k| !k.is_empty())
                    .cloned()
            });
            ProviderKeyState {
                provider,
                key,
                removable,
            }
        })
        .collect();

    let keyed = |p: SearchProvider| {
        providers
            .iter()
            .any(|st| st.provider == p && st.key.is_some())
    };

    let stored = db::get_setting(pool, db::WEB_SEARCH_PROVIDER_KEY).await?;
    let stored = stored.and_then(|s| match s.parse::<SearchProvider>() {
        Ok(p) => Some(p),
        Err(_) => {
            warn!(
                value = %s,
                "Stored {} is not a known search provider; ignoring",
                db::WEB_SEARCH_PROVIDER_KEY
            );
            None
        }
    });

    let selected = stored
        .filter(|p| keyed(*p))
        .or_else(|| {
            cfg.provider
                .parse::<SearchProvider>()
                .ok()
                .filter(|p| keyed(*p))
        })
        .or_else(|| {
            providers
                .iter()
                .find(|st| st.key.is_some())
                .map(|st| st.provider)
        });

    Ok(WebSearchState {
        providers,
        selected,
    })
}
