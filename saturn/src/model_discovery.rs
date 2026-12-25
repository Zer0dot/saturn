//! Provider model discovery: paginated fetch of a provider's Models API,
//! persisted as one settings blob and held in `Arc<RwLock<…>>` app-wide.
//! Discovered ids extend the dispatchable registry and seed per-model
//! context limits; a failed refresh always keeps the previous set.

use crate::events::{self, EventBus, SystemEvent};
use crate::provider_keys::ProviderName;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, RwLock};

/// Upper bound on pagination follow-through; exceeding it aborts the refresh.
const MAX_PAGES: usize = 32;

/// Wire header required by the Anthropic Models API.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Blobs written before discovery was multi-provider hold Anthropic rows only.
fn default_provider() -> ProviderName {
    ProviderName::Anthropic
}

/// One discovered model, as persisted in the `discovered_models` settings blob.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: String,
    /// Which BYOK slot dispatches this model; also its picker grouping.
    #[serde(default = "default_provider")]
    pub provider: ProviderName,
    /// Context window in tokens; seeds the effective per-model context config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    /// Provider-reported thinking support (Gemini `thinking`); `Some(false)`
    /// makes reasoning effort non-adjustable. `None` = not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
}

/// Latest successful refresh, grouped by provider; a refresh moves its own
/// slice to the tail, preserving the provider's API order within it.
pub type DiscoveredModels = Vec<DiscoveredModel>;

/// One provider's discovery bookkeeping: when it last succeeded, which ids it
/// newly listed, and every id it has ever listed (so a dropped id is retired).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryMeta {
    pub discovered_at: i64,
    /// Latest listed ids in provider order; kept for custom providers only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default)]
    pub new_models: Vec<String>,
    #[serde(default)]
    pub seen: Vec<String>,
    /// Input modalities per latest listed id; ids that reported none are absent.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::media_capabilities::deserialize_reports"
    )]
    pub input_modalities: BTreeMap<String, crate::media_capabilities::Modalities>,
    /// Normalized base_url the latest listing came from; reports bind to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl DiscoveryMeta {
    /// The meta after a successful run listing `fetched` over `previous`.
    /// A first run marks nothing new; an unchanged run keeps the last marks.
    /// Unlisted ids stay in `seen` only while `keep` holds, bounding its size.
    pub fn advance(
        prior: Option<&DiscoveryMeta>,
        previous: &[String],
        fetched: &[String],
        now: i64,
        keep: impl Fn(&str) -> bool,
    ) -> DiscoveryMeta {
        let before: HashSet<&str> = previous.iter().map(String::as_str).collect();
        let after: HashSet<&str> = fetched.iter().map(String::as_str).collect();
        let new_models = if previous.is_empty() {
            Vec::new()
        } else if before == after {
            prior.map(|m| m.new_models.clone()).unwrap_or_default()
        } else {
            fetched
                .iter()
                .filter(|id| !before.contains(id.as_str()))
                .cloned()
                .collect()
        };
        let prior_seen = prior.map(|m| m.seen.as_slice()).unwrap_or_default();
        let mut seen = Vec::new();
        let mut known = HashSet::new();
        for id in prior_seen.iter().chain(previous).chain(fetched) {
            let listed = after.contains(id.as_str());
            if (listed || keep(id)) && known.insert(id.as_str()) {
                seen.push(id.clone());
            }
        }
        DiscoveryMeta {
            discovered_at: now,
            models: Vec::new(),
            new_models,
            seen,
            input_modalities: BTreeMap::new(),
            base_url: None,
        }
    }

    /// Ids discovery listed before but not in `current`.
    pub fn retired(&self, current: &[String]) -> Vec<String> {
        let current: HashSet<&str> = current.iter().map(String::as_str).collect();
        self.seen
            .iter()
            .filter(|id| !current.contains(id.as_str()))
            .cloned()
            .collect()
    }
}

/// An OpenAI id without the wire namespace a selection may carry.
pub(crate) fn without_openai_wire(id: &str) -> &str {
    id.strip_prefix("openai::")
        .or_else(|| id.strip_prefix("openai_resp::"))
        .unwrap_or(id)
}

/// Look up a discovered model by id (= genai name for every discovered row).
/// Either wire namespace finds an OpenAI row, however the row is spelled.
pub fn find_discovered<'a>(models: &'a [DiscoveredModel], id: &str) -> Option<&'a DiscoveredModel> {
    let respelled = |m: &&DiscoveredModel| {
        let bare = without_openai_wire(id);
        bare != id && m.provider == ProviderName::OpenAI && without_openai_wire(&m.id) == bare
    };
    let exact = models.iter().find(|m| m.id == id);
    exact.or_else(|| models.iter().find(respelled))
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

/// `find_discovered` extended to dated snapshots (exact id wins, else the
/// newest `<name>-YYYYMMDD`). Discovered ids are bare for Anthropic but
/// namespaced elsewhere, so the full resolved name is tried before the bare one.
pub fn find_discovered_for_model<'a>(
    models: &'a [DiscoveredModel],
    name: &str,
) -> Option<&'a DiscoveredModel> {
    let exact_or_dated = |n: &str| {
        find_discovered(models, n).or_else(|| {
            // Matched ids differ only in the 8-digit date, so id order = date order.
            models
                .iter()
                .filter(|m| id_matches_model(&m.id, n))
                .max_by_key(|m| &m.id)
        })
    };
    exact_or_dated(name).or_else(|| {
        let bare = name.rsplit("::").next().unwrap_or(name);
        if bare == name {
            return None;
        }
        exact_or_dated(bare)
    })
}

/// Window seeding a model's context config when no override sets one:
/// API-key discovery > built-in family default.
pub fn seeded_context_window(
    discovered: &[DiscoveredModel],
    resolved_model: &str,
) -> Option<usize> {
    reported_context_window(discovered, resolved_model)
        .or_else(|| crate::config::builtin_context_window(resolved_model))
}

pub fn reported_context_window(
    discovered: &[DiscoveredModel],
    resolved_model: &str,
) -> Option<usize> {
    find_discovered_for_model(discovered, resolved_model).and_then(|m| m.max_input_tokens)
}

pub fn seeded_max_output_tokens(
    discovered: &[DiscoveredModel],
    resolved_model: &str,
) -> Option<u32> {
    let cap = |tokens: usize| u32::try_from(tokens).ok();
    find_discovered_for_model(discovered, resolved_model)
        .and_then(|m| m.max_output_tokens)
        .and_then(cap)
        .or_else(|| crate::config::builtin_max_output_tokens(resolved_model))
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
    #[serde(flatten)]
    rest: serde_json::Value,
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
            provider: ProviderName::Anthropic,
            max_input_tokens,
            max_output_tokens: self.max_tokens,
            supports_thinking: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPage {
    #[serde(default)]
    models: Vec<GeminiPageModel>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPageModel {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    input_token_limit: Option<usize>,
    #[serde(default)]
    output_token_limit: Option<usize>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
    #[serde(default)]
    thinking: Option<bool>,
}

impl GeminiPageModel {
    /// Bare id with Google's `models/` collection prefix removed.
    fn bare_name(&self) -> &str {
        self.name.strip_prefix("models/").unwrap_or(&self.name)
    }

    fn into_discovered(self) -> DiscoveredModel {
        let bare = self.bare_name().to_string();
        let display_name = match self.display_name {
            Some(name) if !name.trim().is_empty() => name,
            _ => bare.clone(),
        };
        let max_input_tokens = self
            .input_token_limit
            .filter(|v| *v >= crate::config::MIN_CONTEXT_TOKENS);
        DiscoveredModel {
            // Namespaced so the id doubles as the dispatchable genai name.
            id: format!("gemini::{bare}"),
            display_name,
            provider: ProviderName::Gemini,
            max_input_tokens,
            max_output_tokens: self.output_token_limit,
            supports_thinking: self.thinking,
        }
    }
}

/// OpenAI and DeepSeek listings: `{"object":"list","data":[…]}`, unpaginated,
/// with no display-name or token-limit fields.
#[derive(Deserialize)]
struct OpenAiShapedPage {
    #[serde(default)]
    data: Vec<ListedModel>,
}

#[derive(Deserialize)]
struct ListedModel {
    id: String,
    #[serde(flatten)]
    rest: serde_json::Value,
}

impl ListedModel {
    fn into_row(self, provider: ProviderName, id: String) -> DiscoveredModel {
        DiscoveredModel {
            id,
            display_name: self.id,
            provider,
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
        }
    }

    fn into_deepseek(self) -> DiscoveredModel {
        // Namespaced so the id doubles as the dispatchable genai name.
        let id = format!("deepseek::{}", self.id);
        self.into_row(ProviderName::DeepSeek, id)
    }
}

/// Whether a Gemini-listed model can back an agent: needs `generateContent`
/// and must not be a generation/specialist line, which reject tool calls.
fn gemini_model_is_agent_capable(name: &str, methods: &[String]) -> bool {
    if !methods.iter().any(|m| m == "generateContent") {
        return false;
    }
    let n = name.to_ascii_lowercase();
    // Gemma gained native tool calling in 4; earlier lines can't drive agents.
    if n.contains("gemma") {
        return gemma_major_version(&n).is_some_and(|v| v >= 4);
    }
    const NON_AGENT_MARKERS: &[&str] = &[
        "-image",
        "-tts",
        "-live",
        "native-audio",
        "computer-use",
        "embedding",
        "robotics",
        "aqa",
        "learnlm",
        "omni",
        "veo",
        "imagen",
        "lyria",
        "deep-research",
        "antigravity",
    ];
    !NON_AGENT_MARKERS.iter().any(|m| n.contains(m))
}

/// Major version of a `gemma-<n>…` id; `None` for prefixed variants such as
/// `codegemma`/`paligemma`.
fn gemma_major_version(name: &str) -> Option<u32> {
    name.strip_prefix("gemma-")?
        .split(['-', '.'])
        .next()?
        .parse()
        .ok()
}

fn discovery_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("http client build failed: {e}"))
}

/// Send one models request; non-2xx or an undecodable body is an error.
async fn fetch_page<T: serde::de::DeserializeOwned>(
    req: reqwest::RequestBuilder,
) -> Result<T, String> {
    // reqwest errors carry the URL at most — never request headers/key.
    let resp = req
        .send()
        .await
        .map_err(|e| format!("models request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("models API returned {}", resp.status()));
    }
    resp.json()
        .await
        .map_err(|e| format!("models response malformed: {e}"))
}

/// A fetch's models plus the input modalities each id's listing reported.
#[derive(Debug, Default)]
pub struct Fetched {
    pub models: DiscoveredModels,
    pub reports: BTreeMap<String, crate::media_capabilities::Modalities>,
}

impl From<DiscoveredModels> for Fetched {
    fn from(models: DiscoveredModels) -> Self {
        Self {
            models,
            reports: BTreeMap::new(),
        }
    }
}

/// Input modalities one models-listing entry reports, in any documented
/// shape; `None` when it reports none.
pub(crate) fn reported_modalities(
    model: &serde_json::Value,
) -> Option<crate::media_capabilities::Modalities> {
    // OpenRouter nests the list under `architecture`; DeepSeek and xAI don't.
    let list = model
        .pointer("/architecture/input_modalities")
        .or_else(|| model.get("input_modalities"))
        .and_then(|v| v.as_array());
    if let Some(list) = list {
        let names: Vec<String> = list
            .iter()
            .filter_map(|m| m.as_str())
            .map(|name| name.trim().to_ascii_lowercase())
            .collect();
        return Some(crate::media_capabilities::Modalities::from_names(&names));
    }
    let flag = |path: &str| model.pointer(path).and_then(|v| v.as_bool());
    // Anthropic `capabilities.*_input.supported`, Mistral `capabilities.vision`,
    // Moonshot `supports_image_in`.
    let report = crate::media_capabilities::Modalities {
        image: flag("/capabilities/image_input/supported")
            .or_else(|| flag("/capabilities/vision"))
            .or_else(|| flag("/supports_image_in")),
        pdf: flag("/capabilities/pdf_input/supported"),
        // Mistral takes `input_audio` as a bare string, not genai's object.
        audio: None,
    };
    (!report.is_unset()).then_some(report)
}

/// Anthropic models from `base_url`, following `after_id`/`has_more`. Every
/// fetcher is all-or-nothing: one bad page can never replace the persisted set.
pub async fn fetch_anthropic_models(
    base_url: &str,
    api_key: &str,
) -> Result<DiscoveredModels, String> {
    fetch_anthropic_listing(base_url, api_key)
        .await
        .map(|listing| listing.models)
}

/// [`fetch_anthropic_models`] plus each id's reported `capabilities`.
pub async fn fetch_anthropic_listing(base_url: &str, api_key: &str) -> Result<Fetched, String> {
    let client = discovery_client()?;

    let mut out = Fetched::default();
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
        let page: Page = fetch_page(req).await?;
        let cursor = page
            .last_id
            .clone()
            .or_else(|| page.data.last().map(|m| m.id.clone()));
        for m in page.data {
            if find_discovered(&out.models, &m.id).is_none() {
                if let Some(report) = reported_modalities(&m.rest) {
                    out.reports.insert(m.id.clone(), report);
                }
                out.models.push(m.into_discovered());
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

/// Agent-capable Gemini models from `base_url`, following `nextPageToken`.
pub async fn fetch_gemini_models(
    base_url: &str,
    api_key: &str,
) -> Result<DiscoveredModels, String> {
    let client = discovery_client()?;

    let mut out: DiscoveredModels = Vec::new();
    let mut page_token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        // Key rides the header, never `?key=`: logged URLs would leak it.
        let mut req = client
            .get(base_url)
            .header("x-goog-api-key", api_key)
            .query(&[("pageSize", "1000")]);
        if let Some(ref token) = page_token {
            req = req.query(&[("pageToken", token.as_str())]);
        }
        let page: GeminiPage = fetch_page(req).await?;
        for m in page.models {
            // Only the `models/` collection is dispatchable as a plain id;
            // `tunedModels/…` would mint an id that resolves to nothing.
            if !m.name.starts_with("models/") {
                continue;
            }
            if !gemini_model_is_agent_capable(m.bare_name(), &m.supported_generation_methods) {
                continue;
            }
            let model = m.into_discovered();
            if find_discovered(&out, &model.id).is_none() {
                out.push(model);
            }
        }
        match page.next_page_token.filter(|t| !t.is_empty()) {
            Some(token) => page_token = Some(token),
            None => return Ok(out),
        }
    }
    Err(format!("models API pagination exceeded {MAX_PAGES} pages"))
}

/// DeepSeek models from `base_url` (one unpaginated request).
pub async fn fetch_deepseek_models(
    base_url: &str,
    api_key: &str,
) -> Result<DiscoveredModels, String> {
    fetch_deepseek_listing(base_url, api_key)
        .await
        .map(|listing| listing.models)
}

/// [`fetch_deepseek_models`] plus each id's reported `input_modalities`.
pub async fn fetch_deepseek_listing(base_url: &str, api_key: &str) -> Result<Fetched, String> {
    let req = discovery_client()?.get(base_url).bearer_auth(api_key);
    let page: OpenAiShapedPage = fetch_page(req).await?;
    let mut out = Fetched::default();
    for m in page.data {
        let report = reported_modalities(&m.rest);
        let model = m.into_deepseek();
        if find_discovered(&out.models, &model.id).is_none() {
            if let Some(report) = report {
                out.reports.insert(model.id.clone(), report);
            }
            out.models.push(model);
        }
    }
    Ok(out)
}

/// Catalog id for an OpenAI-listed model, or `None` when it cannot back an
/// agent. An id genai sends to Responses stays bare: `openai_resp::` names
/// belong to the Codex sign-in. Any other bare id could dispatch to Ollama.
fn openai_catalog_id(id: &str) -> Option<String> {
    const NON_AGENT_MARKERS: &[&str] = &[
        "whisper",
        "tts",
        "dall-e",
        "embedding",
        "moderation",
        "image",
        "audio",
        "realtime",
        "live",
        "transcribe",
        "search",
        "deep-research",
        "instruct",
        "davinci",
        "babbage",
        "computer-use",
        "chatgpt",
        "o1-mini",
        "o1-preview",
        "sora",
    ];
    // `ft:<base>:<org>:…` or `<base>:ft-…`: only the base names the model.
    let base = id.strip_prefix("ft:").unwrap_or(id);
    let base = base.split(':').next().unwrap_or(base);
    // Whole segments, so `search` does not match `research`.
    let segments = format!("-{}-", base.to_ascii_lowercase().replace('.', "-"));
    let has = |marker: &&str| segments.contains(&format!("-{marker}-"));
    // ChatGPT-tuned `gpt-5-chat-latest` rejects tools; `chat-latest` is listed.
    if NON_AGENT_MARKERS.iter().any(has) || segments[1..].contains("-chat-") {
        return None;
    }
    if crate::config::uses_openai_responses(id) {
        return Some(id.to_string());
    }
    // Lines only Responses serves would be dead rows on Chat.
    (!["codex", "pro"].iter().any(has)).then(|| format!("openai::{id}"))
}

/// OpenAI models from `base_url` (one unpaginated request), one row per id.
pub async fn fetch_openai_models(
    base_url: &str,
    api_key: &str,
) -> Result<DiscoveredModels, String> {
    // Key rides the header, never the URL: logged URLs would leak it.
    let req = discovery_client()?.get(base_url).bearer_auth(api_key);
    let page: OpenAiShapedPage = fetch_page(req).await?;

    let mut out: DiscoveredModels = Vec::new();
    for m in page.data {
        let Some(id) = openai_catalog_id(&m.id) else {
            continue;
        };
        if find_discovered(&out, &id).is_none() {
            out.push(m.into_row(ProviderName::OpenAI, id));
        }
    }
    Ok(out)
}

/// Same model set regardless of API ordering (a reorder is not a change).
fn same_models_ignoring_order(a: &[DiscoveredModel], b: &[DiscoveredModel]) -> bool {
    a.len() == b.len() && a.iter().all(|m| b.contains(m))
}

/// Providers with a discovery fetcher. `discovery_url` and the fetch dispatch
/// must cover every entry.
pub const DISCOVERY_PROVIDERS: &[ProviderName] = &[
    ProviderName::Anthropic,
    ProviderName::Gemini,
    ProviderName::OpenAI,
    ProviderName::DeepSeek,
];

/// Whether `provider` has a discovery fetcher; the rest are registry-only.
pub fn supports_discovery(provider: ProviderName) -> bool {
    DISCOVERY_PROVIDERS.contains(&provider)
}

/// The discovery endpoint for `provider`, or `None` when it has no fetcher.
pub fn discovery_url(config: &crate::config::Config, provider: ProviderName) -> Option<&str> {
    match provider {
        ProviderName::Anthropic => Some(&config.discovery.anthropic_models_url),
        ProviderName::Gemini => Some(&config.discovery.gemini_models_url),
        ProviderName::OpenAI => Some(&config.discovery.openai_models_url),
        ProviderName::DeepSeek => Some(&config.discovery.deepseek_models_url),
        _ => None,
    }
}

/// Serializes read→persist→swap across all providers; the merge reads every
/// provider's rows, so concurrent commits would each drop the other's slice.
static COMMIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Held across a provider's fetch so a stale result can't land after a
/// fresher one; per-provider so one slow fetch can't stall a sibling.
fn refresh_lock(provider: ProviderName) -> Option<&'static tokio::sync::Mutex<()>> {
    static LOCKS: [tokio::sync::Mutex<()>; DISCOVERY_PROVIDERS.len()] =
        [const { tokio::sync::Mutex::const_new(()) }; DISCOVERY_PROVIDERS.len()];
    let index = DISCOVERY_PROVIDERS.iter().position(|p| *p == provider)?;
    Some(&LOCKS[index])
}

/// Fetch + persist + swap `provider`'s slice, emitting `models.updated` when
/// it changed. Other providers' rows pass through; on failure nothing moves.
/// `Ok(true)` = set changed; `Err` = fetch/persist failed or the API returned
/// no models while a previous set existed (previous set kept either way).
pub async fn refresh_provider_models(
    pool: &SqlitePool,
    provider: ProviderName,
    base_url: &str,
    api_key: &str,
    store: &Arc<RwLock<DiscoveredModels>>,
    events: &EventBus,
) -> Result<bool, String> {
    let _serialized = match refresh_lock(provider) {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    if provider == ProviderName::OpenAI {
        // Saving a key refreshes; its organization may be verified by now.
        crate::executor::reasoning_summary::forget(api_key);
    }
    let fetch = match provider {
        ProviderName::Anthropic => fetch_anthropic_listing(base_url, api_key).await,
        ProviderName::Gemini => fetch_gemini_models(base_url, api_key)
            .await
            .map(Fetched::from),
        ProviderName::OpenAI => fetch_openai_models(base_url, api_key)
            .await
            .map(Fetched::from),
        ProviderName::DeepSeek => fetch_deepseek_listing(base_url, api_key).await,
        other => {
            tracing::warn!(
                provider = other.as_str(),
                "Discovery requested for a provider with no fetcher"
            );
            return Err(format!("{} has no discovery fetcher", other.as_str()));
        }
    };
    let Fetched {
        models: fetched,
        reports,
    } = match fetch {
        Ok(listing) => listing,
        Err(e) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = %e,
                "Model discovery failed; keeping previous set"
            );
            return Err(e);
        }
    };
    // Always after the provider lock: the fixed order prevents deadlock.
    let _commit = COMMIT_LOCK.lock().await;

    // A 200 whose body omits the models array parses as an empty success,
    // which would otherwise delete the provider's slice.
    if fetched.is_empty() {
        let had_rows = {
            let guard = store.read().unwrap_or_else(|p| p.into_inner());
            guard.iter().any(|m| m.provider == provider)
        };
        if had_rows {
            tracing::warn!(
                provider = provider.as_str(),
                "Model discovery returned no usable models; keeping previous set"
            );
            return Err("models API returned no usable models; keeping previous set".to_string());
        }
    }

    let fetched_ids: Vec<String> = fetched.iter().map(|m| m.id.clone()).collect();
    let (previous, merged) = {
        let guard = store.read().unwrap_or_else(|p| p.into_inner());
        let mine: Vec<DiscoveredModel> = guard
            .iter()
            .filter(|m| m.provider == provider)
            .cloned()
            .collect();
        // An id this listing only spells differently is neither new nor retired.
        let previous: Vec<String> = mine
            .iter()
            .map(|m| find_discovered(&fetched, &m.id).unwrap_or(m).id.clone())
            .collect();
        if same_models_ignoring_order(&mine, &fetched) {
            (previous, None)
        } else {
            let mut merged: Vec<DiscoveredModel> = guard
                .iter()
                .filter(|m| m.provider != provider)
                .cloned()
                .collect();
            merged.extend(fetched);
            (previous, Some(merged))
        }
    };
    let changed = merged.is_some();
    if let Some(merged) = merged {
        if let Err(e) = crate::db::set_discovered_models(pool, &merged).await {
            tracing::warn!(error = %e, "Failed to persist discovered models; keeping previous set");
            return Err(format!("failed to persist discovered models: {e}"));
        }
        *store.write().unwrap_or_else(|p| p.into_inner()) = merged;
    }
    let reports_changed =
        record_discovery(pool, provider, base_url, &previous, &fetched_ids, reports).await;
    if changed || reports_changed {
        events::emit(
            events,
            SystemEvent::ModelsUpdated {
                provider: provider.as_str().to_string(),
            },
        );
    }
    Ok(changed)
}

/// Persist `provider`'s bookkeeping after a successful run; callers hold
/// `COMMIT_LOCK`. A failed write only loses the new/retired marks and
/// reports. `true` when the stored reports changed.
async fn record_discovery(
    pool: &SqlitePool,
    provider: ProviderName,
    base_url: &str,
    previous: &[String],
    fetched: &[String],
    reports: BTreeMap<String, crate::media_capabilities::Modalities>,
) -> bool {
    let mut all = match crate::db::get_discovery_meta(pool).await {
        Ok(all) => all,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to read discovery meta");
            return false;
        }
    };
    let mut next = DiscoveryMeta::advance(
        all.get(provider.as_str()),
        previous,
        fetched,
        chrono::Utc::now().timestamp(),
        |id| {
            crate::config::BUILTIN_MODELS.iter().any(|m| {
                m.provider == provider && (m.id == id || id_matches_model(id, m.genai_name))
            })
        },
    );
    let changed = all
        .get(provider.as_str())
        .map_or(!reports.is_empty(), |prior| {
            prior.input_modalities != reports
                || (!reports.is_empty() && prior.base_url.as_deref() != Some(base_url))
        });
    next.input_modalities = reports;
    next.base_url = Some(base_url.to_string());
    all.insert(provider.as_str().to_string(), next);
    if let Err(e) = crate::db::set_discovery_meta(pool, &all).await {
        tracing::warn!(error = %e, "Failed to persist discovery meta");
        return false;
    }
    changed
}

/// Seed the shared store from the persisted blob, then spawn a background
/// refresh for every discovery-capable provider that has a key.
pub async fn init_discovered_models(
    pool: &SqlitePool,
    config: &crate::config::Config,
    provider_keys: &Arc<RwLock<crate::provider_keys::ProviderKeys>>,
    events: &EventBus,
) -> Result<Arc<RwLock<DiscoveredModels>>, sqlx::Error> {
    let store = Arc::new(RwLock::new(crate::db::get_discovered_models(pool).await?));
    for &provider in DISCOVERY_PROVIDERS {
        let Some(url) = discovery_url(config, provider) else {
            continue;
        };
        let key = provider_keys
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(provider)
            .map(str::to_string);
        let Some(key) = key else { continue };
        let pool = pool.clone();
        let url = url.to_string();
        let store = store.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let _ = refresh_provider_models(&pool, provider, &url, &key, &store, &events).await;
        });
    }
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_capabilities::Modalities;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn every_discovery_provider_refreshes_under_its_own_lock() {
        let locks: std::collections::HashSet<_> = DISCOVERY_PROVIDERS
            .iter()
            .map(|p| refresh_lock(*p).unwrap() as *const _)
            .collect();
        assert_eq!(locks.len(), DISCOVERY_PROVIDERS.len());
        assert!(refresh_lock(ProviderName::Moonshot).is_none());
    }

    #[test]
    fn first_run_marks_nothing_new_then_changes_mark_only_additions() {
        let first = DiscoveryMeta::advance(None, &[], &ids(&["a", "b"]), 10, |_| true);
        assert!(first.new_models.is_empty());
        assert_eq!(first.seen, ids(&["a", "b"]));
        assert_eq!(first.discovered_at, 10);

        let second = DiscoveryMeta::advance(
            Some(&first),
            &ids(&["a", "b"]),
            &ids(&["c", "a"]),
            20,
            |_| true,
        );
        assert_eq!(second.new_models, ids(&["c"]));
        assert_eq!(second.seen, ids(&["a", "b", "c"]));
        assert_eq!(second.retired(&ids(&["c", "a"])), ids(&["b"]));

        let unchanged = DiscoveryMeta::advance(
            Some(&second),
            &ids(&["c", "a"]),
            &ids(&["a", "c"]),
            30,
            |_| true,
        );
        assert_eq!(
            unchanged.new_models,
            ids(&["c"]),
            "an unchanged rerun keeps marks"
        );
        assert_eq!(unchanged.discovered_at, 30);
    }

    #[test]
    fn legacy_slice_without_meta_counts_as_seen() {
        let meta = DiscoveryMeta::advance(None, &ids(&["old"]), &ids(&["new"]), 5, |_| true);
        assert_eq!(meta.new_models, ids(&["new"]));
        assert_eq!(meta.retired(&ids(&["new"])), ids(&["old"]));
    }

    #[test]
    fn seen_drops_unlisted_ids_the_caller_no_longer_keeps() {
        let first =
            DiscoveryMeta::advance(None, &[], &ids(&["kept", "gone", "stay"]), 1, |_| false);
        let next = DiscoveryMeta::advance(
            Some(&first),
            &ids(&["kept", "gone", "stay"]),
            &ids(&["stay"]),
            2,
            |id| id == "kept",
        );
        assert_eq!(next.seen, ids(&["kept", "stay"]));
        assert_eq!(next.retired(&ids(&["stay"])), ids(&["kept"]));
    }

    fn discovered(id: &str, provider: ProviderName) -> DiscoveredModel {
        DiscoveredModel {
            id: id.to_string(),
            display_name: id.to_string(),
            provider,
            max_input_tokens: Some(1_000_000),
            max_output_tokens: Some(64_000),
            supports_thinking: None,
        }
    }

    #[test]
    fn lookup_resolves_bare_and_namespaced_discovered_ids() {
        // Anthropic discovers bare ids while pins spell `adapter::name`, and
        // Gemini discovers namespaced ones. Matching only one spelling leaves
        // the other looking undiscovered — no window, no output cap.
        let models = vec![
            discovered("claude-opus-4-8", ProviderName::Anthropic),
            discovered("gemini::gemini-3.7-flash", ProviderName::Gemini),
            discovered("gpt-5.5", ProviderName::OpenAI),
            discovered("openai::gpt-4o", ProviderName::OpenAI),
        ];
        for name in [
            "claude-opus-4-8",
            "anthropic::claude-opus-4-8",
            "gemini::gemini-3.7-flash",
            "openai::gpt-5.5",
            "openai_resp::gpt-5.5",
            "openai_resp::gpt-4o",
        ] {
            assert!(
                find_discovered_for_model(&models, name).is_some(),
                "{name} must resolve"
            );
        }
        for name in ["anthropic::other", "gpt-4o", "openai::claude-opus-4-9"] {
            assert!(find_discovered_for_model(&models, name).is_none(), "{name}");
        }
        assert!(find_discovered(&models, "openai::claude-opus-4-8").is_none());
    }

    fn flags(image: Option<bool>, pdf: Option<bool>, audio: Option<bool>) -> Modalities {
        Modalities { image, pdf, audio }
    }

    #[test]
    fn each_documented_listing_shape_parses() {
        let cases = [
            (
                serde_json::json!({"id": "anthropic/claude-sonnet-4.5",
                    "architecture": {"input_modalities": ["text", "image", "file"]}}),
                Some(flags(Some(true), Some(true), Some(false))),
            ),
            (
                serde_json::json!({"id": "deepseek-v4-pro",
                    "input_modalities": ["text", "image"], "output_modalities": ["text"]}),
                Some(flags(Some(true), Some(false), Some(false))),
            ),
            (
                serde_json::json!({"id": "grok-x", "input_modalities": ["text", "Audio"]}),
                Some(flags(Some(false), Some(false), Some(true))),
            ),
            (
                serde_json::json!({"id": "claude-opus-4-8", "capabilities": {
                    "image_input": {"supported": true}, "pdf_input": {"supported": false}}}),
                Some(flags(Some(true), Some(false), None)),
            ),
            (
                serde_json::json!({"id": "voxtral-small",
                    "capabilities": {"vision": false, "audio": true, "ocr": false}}),
                Some(flags(Some(false), None, None)),
            ),
            (
                serde_json::json!({"id": "kimi-k3", "supports_image_in": true,
                    "supports_video_in": false}),
                Some(flags(Some(true), None, None)),
            ),
            (
                serde_json::json!({"id": "subq-savant-1.4", "name": "SubQ Savant 1.4",
                    "object": "model", "created": 0, "owned_by": "subquadratic"}),
                None,
            ),
            (
                serde_json::json!({"id": "claude-quiet-1", "capabilities": null}),
                None,
            ),
        ];
        for (model, expected) in cases {
            assert_eq!(reported_modalities(&model), expected, "{model}");
        }
    }

    #[test]
    fn parses_openai_shaped_page_into_namespaced_models() {
        let body = r#"{
            "object": "list",
            "data": [
                {"id": "deepseek-chat", "object": "model", "created": 1700000000, "owned_by": "deepseek"},
                {"id": "deepseek-reasoner", "object": "model", "created": 1700000001, "owned_by": "deepseek"}
            ]
        }"#;
        let page: OpenAiShapedPage = serde_json::from_str(body).unwrap();
        let models: Vec<DiscoveredModel> = page
            .data
            .into_iter()
            .map(ListedModel::into_deepseek)
            .collect();

        assert_eq!(models.len(), 2);
        // Namespaced so the id is the dispatchable genai name, like Gemini.
        assert_eq!(models[0].id, "deepseek::deepseek-chat");
        assert_eq!(models[0].display_name, "deepseek-chat");
        assert_eq!(models[0].provider, ProviderName::DeepSeek);
        // The wire shape carries no token limits; they stay unset.
        assert_eq!(models[0].max_input_tokens, None);
        assert_eq!(models[0].max_output_tokens, None);
        assert_eq!(models[1].id, "deepseek::deepseek-reasoner");
    }

    #[test]
    fn deepseek_page_without_data_parses_as_empty() {
        // A 200 whose body omits `data` must not error; the refresh layer
        // treats an empty fetch as "keep the previous set".
        let page: OpenAiShapedPage = serde_json::from_str(r#"{"object":"list"}"#).unwrap();
        assert!(page.data.is_empty());
    }

    #[test]
    fn supports_discovery_and_url_cover_deepseek() {
        assert!(supports_discovery(ProviderName::DeepSeek));
        let config = crate::config::Config::default();
        assert_eq!(
            discovery_url(&config, ProviderName::DeepSeek),
            Some("https://api.deepseek.com/v1/models")
        );
    }
}
