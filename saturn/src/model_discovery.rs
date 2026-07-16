//! Anthropic model discovery: paginated fetch of the provider's Models API,
//! persisted as one settings blob and held in `Arc<RwLock<…>>` app-wide.
//! Discovered ids extend the dispatchable registry and seed per-model
//! context limits; a failed refresh always keeps the previous set.

use crate::events::{self, SystemEvent};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

/// Upper bound on pagination follow-through; exceeding it aborts the refresh.
const MAX_PAGES: usize = 32;

/// Wire header required by the Anthropic Models API.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// One discovered model, as persisted in the `discovered_models` settings blob.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: String,
    /// Context window in tokens; seeds the effective per-model context config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
}

/// Latest successful refresh, API order preserved; replaced wholesale.
pub type DiscoveredModels = Vec<DiscoveredModel>;

/// Look up a discovered model by id (= genai name for bare Anthropic models).
pub fn find_discovered<'a>(models: &'a [DiscoveredModel], id: &str) -> Option<&'a DiscoveredModel> {
    models.iter().find(|m| m.id == id)
}

/// True when `id` is `name` itself or its dated snapshot (`<name>-YYYYMMDD`);
/// the Anthropic Models API lists both shapes across model generations.
pub fn id_matches_model(id: &str, name: &str) -> bool {
    if id == name {
        return true;
    }
    id.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
}

/// `find_discovered` extended to dated snapshots: exact id wins, else the
/// newest `<name>-YYYYMMDD` entry (date order, independent of API order).
pub fn find_discovered_for_model<'a>(
    models: &'a [DiscoveredModel],
    name: &str,
) -> Option<&'a DiscoveredModel> {
    find_discovered(models, name).or_else(|| {
        // Matched ids differ only in the 8-digit date, so id order = date order.
        models
            .iter()
            .filter(|m| id_matches_model(&m.id, name))
            .max_by_key(|m| &m.id)
    })
}

#[derive(Deserialize)]
struct Page {
    data: Vec<PageModel>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct PageModel {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    max_input_tokens: Option<usize>,
    #[serde(default)]
    max_tokens: Option<usize>,
}

impl PageModel {
    fn into_discovered(self) -> DiscoveredModel {
        let display_name = match self.display_name {
            Some(name) if !name.trim().is_empty() => name,
            _ => self.id.clone(),
        };
        // A window below the compaction floor would seed a degenerate config.
        let max_input_tokens = self
            .max_input_tokens
            .filter(|v| *v >= crate::config::MIN_CONTEXT_TOKENS);
        DiscoveredModel {
            id: self.id,
            display_name,
            max_input_tokens,
            max_output_tokens: self.max_tokens,
        }
    }
}

/// Fetch the full model list from `base_url`, following `after_id`/`has_more`
/// pagination to exhaustion. Any failed page fails the whole fetch, so a
/// partial or malformed response can never replace the persisted set.
pub async fn fetch_anthropic_models(
    base_url: &str,
    api_key: &str,
) -> Result<DiscoveredModels, String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("http client build failed: {e}"))?;

    let mut out: DiscoveredModels = Vec::new();
    let mut after_id: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut req = client
            .get(base_url)
            .header("x-api-key", api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .query(&[("limit", "100")]);
        if let Some(ref id) = after_id {
            req = req.query(&[("after_id", id.as_str())]);
        }
        // reqwest errors carry the URL at most — never request headers/key.
        let resp = req
            .send()
            .await
            .map_err(|e| format!("models request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("models API returned {}", resp.status()));
        }
        let page: Page = resp
            .json()
            .await
            .map_err(|e| format!("models response malformed: {e}"))?;
        let cursor = page
            .last_id
            .clone()
            .or_else(|| page.data.last().map(|m| m.id.clone()));
        for m in page.data {
            if find_discovered(&out, &m.id).is_none() {
                out.push(m.into_discovered());
            }
        }
        if !page.has_more {
            return Ok(out);
        }
        match cursor {
            Some(id) => after_id = Some(id),
            None => return Err("models API reported has_more without a cursor".to_string()),
        }
    }
    Err(format!("models API pagination exceeded {MAX_PAGES} pages"))
}

/// Serializes fetch→compare→persist→swap so concurrent refreshes can't leave
/// the blob and store holding different sets, and a stale in-flight fetch
/// can't land after (and clobber) a fresher one.
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Same model set regardless of API ordering (a reorder is not a change).
fn same_models_ignoring_order(a: &[DiscoveredModel], b: &[DiscoveredModel]) -> bool {
    a.len() == b.len() && a.iter().all(|m| b.contains(m))
}

/// Fetch + persist + swap the shared store, emitting `models.updated` when
/// the set changed. On any failure the previous set stays authoritative.
/// Returns whether the store was replaced.
pub async fn refresh_anthropic_models(
    pool: &SqlitePool,
    base_url: &str,
    api_key: &str,
    store: &Arc<RwLock<DiscoveredModels>>,
    events: &broadcast::Sender<SystemEvent>,
) -> bool {
    let _serialized = REFRESH_LOCK.lock().await;
    let fetched = match fetch_anthropic_models(base_url, api_key).await {
        Ok(models) => models,
        Err(e) => {
            tracing::warn!(error = %e, "Anthropic model discovery failed; keeping previous set");
            return false;
        }
    };

    let changed = {
        let guard = store.read().unwrap_or_else(|p| p.into_inner());
        !same_models_ignoring_order(&guard, &fetched)
    };
    if !changed {
        return false;
    }
    if let Err(e) = crate::db::set_discovered_models(pool, &fetched).await {
        tracing::warn!(error = %e, "Failed to persist discovered models; keeping previous set");
        return false;
    }
    match store.write() {
        Ok(mut guard) => *guard = fetched,
        Err(poisoned) => *poisoned.into_inner() = fetched,
    }
    events::emit(
        events,
        SystemEvent::ModelsUpdated {
            provider: "anthropic".to_string(),
        },
    );
    true
}

/// Startup wiring: seed the shared store from the persisted blob, then spawn
/// a background refresh when an Anthropic key is configured. Never blocks the
/// caller; on refresh failure the persisted set stays authoritative.
pub async fn init_discovered_models(
    pool: &SqlitePool,
    models_url: &str,
    provider_keys: &Arc<RwLock<crate::provider_keys::ProviderKeys>>,
    events: &broadcast::Sender<SystemEvent>,
) -> Result<Arc<RwLock<DiscoveredModels>>, sqlx::Error> {
    let store = Arc::new(RwLock::new(crate::db::get_discovered_models(pool).await?));
    let anthropic_key = provider_keys
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .get(crate::provider_keys::ProviderName::Anthropic)
        .map(str::to_string);
    if let Some(key) = anthropic_key {
        let pool = pool.clone();
        let url = models_url.to_string();
        let store = store.clone();
        let events = events.clone();
        tokio::spawn(async move {
            refresh_anthropic_models(&pool, &url, &key, &store, &events).await;
        });
    }
    Ok(store)
}
