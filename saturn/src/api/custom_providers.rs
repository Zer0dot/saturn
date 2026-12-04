//! Custom LLM provider API — end-user-defined OpenAI-compatible providers,
//! hot-reloaded into the genai resolver. Session-gated in `api/mod.rs`.
//!
//! Security: `base_url` is user-supplied and reaches the genai HTTP client —
//! create/update/test validate it for SSRF, require https, and disable
//! redirects. API keys are encrypted at rest, never echoed, never logged.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::config::normalize_base_url;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::tools::ssrf_guard;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Json;
use serde::{Deserialize, Serialize};

/// Wire protocols a custom provider may declare; `openai` (default) covers
/// OpenAI-compatible gateways, others allow pinning native protocols later.
const VALID_WIRE_PROTOCOLS: &[&str] = &["openai", "openai_resp", "anthropic", "gemini"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/custom-providers",
            get(list_providers).post(create_provider),
        )
        .route("/custom-providers/test", post(test_provider))
        .route(
            "/custom-providers/{id}",
            put(update_provider).delete(delete_provider),
        )
        .route("/custom-providers/{id}/models", post(add_model))
        .route("/custom-providers/{id}/models/batch", post(batch_models))
        .route("/custom-providers/{id}/discover", post(discover_models))
        .route("/custom-models/{id}", delete(remove_model))
}

#[derive(Deserialize)]
struct CreateProviderRequest {
    display_name: String,
    base_url: String,
    #[serde(default = "default_wire_protocol")]
    wire_protocol: String,
    api_key: String,
}

#[derive(Deserialize)]
struct UpdateProviderRequest {
    display_name: String,
    base_url: String,
    #[serde(default = "default_wire_protocol")]
    wire_protocol: String,
    /// Re-encrypted only when present — a metadata-only edit omits it.
    #[serde(default)]
    api_key: Option<String>,
}

#[derive(Deserialize)]
struct AddModelRequest {
    model_id: String,
    display_label: String,
    #[serde(default)]
    tier_hint: Option<String>,
}

#[derive(Deserialize)]
struct TestRequest {
    base_url: String,
    api_key: String,
}

fn default_wire_protocol() -> String {
    "openai".to_string()
}

#[derive(Serialize)]
struct ProviderResponse {
    id: String,
    display_name: String,
    base_url: String,
    wire_protocol: String,
    has_key: bool,
    created_at: i64,
    /// Set when an OAuth flow owns the row; its mutation routes 409.
    #[serde(skip_serializing_if = "Option::is_none")]
    managed_by: Option<String>,
    models: Vec<db::CustomModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery: Option<DiscoveryView>,
}

/// A custom provider's latest discovery result, as clients see it.
#[derive(Serialize)]
struct DiscoveryView {
    discovered_at: i64,
    models: Vec<String>,
    new_models: Vec<String>,
    /// Ids an earlier run listed that the latest one does not.
    retired: Vec<String>,
}

impl From<crate::model_discovery::DiscoveryMeta> for DiscoveryView {
    fn from(meta: crate::model_discovery::DiscoveryMeta) -> Self {
        Self {
            retired: meta.retired(&meta.models),
            discovered_at: meta.discovered_at,
            models: meta.models,
            new_models: meta.new_models,
        }
    }
}

/// What a caller may do to an OAuth-owned provider row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ManagedAccess {
    /// Edits are always refused: the refresh loop rewrites the row's key and
    /// catalog, so a user change is silently clobbered on the next tick.
    Edit,
    /// Deleting is normally the sign-in's own logout, but with that flow
    /// disabled its route is gone and the row would need DB surgery.
    Delete,
}

#[allow(clippy::result_large_err)]
async fn reject_if_managed(
    state: &AppState,
    id: &str,
    access: ManagedAccess,
) -> Result<(), Response> {
    let owner = match db::get_custom_provider_managed_by(&state.pool, id).await {
        Ok(Some(owner)) => owner,
        Ok(None) => return Ok(()),
        Err(e) => return Err(db_error(e)),
    };
    if access == ManagedAccess::Delete && !owner_is_enabled(state, &owner) {
        return Ok(());
    }
    Err(error_response(
        StatusCode::CONFLICT,
        "provider_managed",
        &format!("this provider is managed by the {owner} sign-in — change it there"),
    ))
}

/// Whether the flow that owns a managed row is live in this build.
fn owner_is_enabled(state: &AppState, owner: &str) -> bool {
    match owner {
        super::auth_codex::MANAGED_BY => state.config.selfhost.codex_oauth,
        _ => false,
    }
}

/// 400 if `value` is blank after trim; error code/message derive from `field`.
#[allow(clippy::result_large_err)]
fn require_non_empty(field: &str, value: &str) -> Result<(), Response> {
    if value.trim().is_empty() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            &format!("invalid_{field}"),
            &format!("{field} must not be empty"),
        ));
    }
    Ok(())
}

/// Requires https (loopback relaxed under SSRF test-bypass env); blocks
/// private/loopback/link-local/6PN. Unboxed Err is heavy either way (allowed).
#[allow(clippy::result_large_err)]
async fn validate_base_url(raw: &str) -> Result<(), Response> {
    let allow_insecure = std::env::var_os(ssrf_guard::TEST_BYPASS_ENV).is_some();
    if !allow_insecure && !raw.starts_with("https://") {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_base_url",
            "base_url must use https",
        ));
    }
    // No grants here: provider base_urls are canvas-wide, not agent-scoped, so
    // a per-agent private-host approval must not widen them.
    if let Err(e) =
        ssrf_guard::validate_url_for_ssrf_async(raw, &ssrf_guard::HostGrants::none()).await
    {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "ssrf_blocked",
            &format!("base_url rejected: {e}"),
        ));
    }
    Ok(())
}

/// Rebuilds the model-override map and swaps it under the write lock;
/// keyed built-in/operator entries win collisions — no hijacking `kimi-k3`.
pub(super) async fn rebuild_and_swap(state: &AppState) -> Result<(), sqlx::Error> {
    rebuild_overrides(
        &state.pool,
        &state.credential_key,
        &state.config,
        &state.models_overrides,
    )
    .await
}

/// [`rebuild_and_swap`] over the pieces it needs, for the user-store refresh
/// (another runtime changed the custom-provider rows).
pub(crate) async fn rebuild_overrides(
    pool: &db::SqlitePool,
    credential_key: &crate::credentials::CredentialKey,
    config: &crate::config::Config,
    models_overrides: &std::sync::RwLock<crate::config::ModelOverridesMap>,
) -> Result<(), sqlx::Error> {
    let merged = config.merged_models();
    let mut map = crate::config::build_models_overrides(&merged);
    let custom =
        db::list_custom_model_overrides(pool, credential_key, config.selfhost.managed_providers())
            .await?;
    crate::config::overlay_custom_models(&mut map, custom);
    let mut guard = models_overrides.write().unwrap_or_else(|e| e.into_inner());
    // Executing clients retain their resolved model through tool rounds and
    // compaction. Keep removed Claude names denied for this process lifetime:
    // dropping their ownership here would silently spend Anthropic's BYOK key.
    // A fresh login's live row naturally replaces its tombstone.
    for (name, previous) in guard.iter() {
        if previous.claude_oauth && !map.contains_key(name) {
            map.insert(
                name.clone(),
                crate::config::ModelOverride {
                    deny: true,
                    ..Default::default()
                },
            );
        }
    }
    *guard = map;
    Ok(())
}

/// Which managed sign-in owns an override entry, live or tombstoned.
fn managed_owner(entry: &crate::config::ModelOverride) -> Option<&'static str> {
    let codex = crate::config::normalize_base_url(crate::codex_oauth::BASE_URL);
    (entry.endpoint.as_deref() == Some(codex.as_str())).then_some(super::auth_codex::MANAGED_BY)
}

/// Every override-map name `managed_by` owns, tombstones included: the set a
/// sign-out interrupts, whatever routed the turn there.
pub(super) fn managed_model_names(
    state: &AppState,
    managed_by: &str,
) -> std::collections::HashSet<String> {
    state
        .models_overrides
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, entry)| managed_owner(entry) == Some(managed_by))
        .map(|(name, _)| name.clone())
        .collect()
}

fn emit_models_updated(state: &AppState) {
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: "custom".to_string(),
        },
    );
}

/// `Err(Response)` unboxed by design — see `validate_base_url`.
#[allow(clippy::result_large_err)]
fn validate_wire_protocol(p: &str) -> Result<(), Response> {
    if VALID_WIRE_PROTOCOLS.contains(&p) {
        Ok(())
    } else {
        Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_wire_protocol",
            &format!(
                "wire_protocol must be one of: {}",
                VALID_WIRE_PROTOCOLS.join(", ")
            ),
        ))
    }
}

async fn list_providers(State(state): State<AppState>) -> Response {
    let providers = match db::list_custom_providers_with_key_status(&state.pool).await {
        Ok(v) => v,
        Err(e) => return db_error(e),
    };
    let mut out = Vec::with_capacity(providers.len());
    for (p, has_key) in providers {
        let models = match db::list_custom_models(&state.pool, &p.id).await {
            Ok(m) => m,
            Err(e) => return db_error(e),
        };
        let discovery = match db::get_custom_discovery(&state.pool, &p.id).await {
            Ok(meta) => meta.map(DiscoveryView::from),
            Err(e) => return db_error(e),
        };
        out.push(ProviderResponse {
            id: p.id,
            display_name: p.display_name,
            base_url: p.base_url,
            wire_protocol: p.wire_protocol,
            has_key,
            created_at: p.created_at,
            managed_by: p.managed_by,
            models,
            discovery,
        });
    }
    Json(serde_json::json!({ "providers": out })).into_response()
}

async fn create_provider(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Json(body): Json<CreateProviderRequest>,
) -> Response {
    if let Err(resp) = require_non_empty("display_name", &body.display_name) {
        return resp;
    }
    if let Err(resp) = validate_wire_protocol(&body.wire_protocol) {
        return resp;
    }
    if let Err(resp) = validate_base_url(body.base_url.trim()).await {
        return resp;
    }
    if let Err(resp) = require_non_empty("api_key", &body.api_key) {
        return resp;
    }
    let base_url = normalize_base_url(body.base_url.trim());
    let id = match db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        body.display_name.trim(),
        &base_url,
        &body.wire_protocol,
        Some(body.api_key.trim()),
    )
    .await
    {
        Ok(id) => id,
        Err(e) => return db_error(e),
    };
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response()
}

async fn update_provider(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
    Json(body): Json<UpdateProviderRequest>,
) -> Response {
    if let Err(resp) = reject_if_managed(&state, &id, ManagedAccess::Edit).await {
        return resp;
    }
    if let Err(resp) = require_non_empty("display_name", &body.display_name) {
        return resp;
    }
    match db::wire_protocol_change_collides(&state.pool, &id, &body.wire_protocol).await {
        Ok(true) => {
            return error_response(
                StatusCode::CONFLICT,
                "genai_name_taken",
                "another provider already registers one of these models under that wire protocol",
            )
        }
        Ok(false) => {}
        Err(e) => return db_error(e),
    }
    if let Err(resp) = validate_wire_protocol(&body.wire_protocol) {
        return resp;
    }
    if let Err(resp) = validate_base_url(body.base_url.trim()).await {
        return resp;
    }
    let api_key = body
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let base_url = normalize_base_url(body.base_url.trim());
    let previous_base = match db::get_custom_provider(&state.pool, &id).await {
        Ok(row) => row.map(|p| normalize_base_url(&p.base_url)),
        Err(e) => return db_error(e),
    };
    let updated = match db::update_custom_provider_checked(
        &state.pool,
        &state.config,
        &state.credential_key,
        &id,
        body.display_name.trim(),
        &base_url,
        &body.wire_protocol,
        api_key,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return model_mutation_error(e),
    };
    if !updated {
        return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider");
    }
    if previous_base.is_some_and(|previous| previous != base_url) {
        let _serialized = CUSTOM_DISCOVERY.lock().await;
        if let Err(e) = db::delete_custom_discovery(&state.pool, &id).await {
            return db_error(e);
        }
    }
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn delete_provider(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = reject_if_managed(&state, &id, ManagedAccess::Delete).await {
        return resp;
    }
    // Deleting a managed row here is only reachable with its sign-in disabled;
    // take the credential with it, in one transaction, or the refresh half is
    // orphaned and keeps being spent.
    let removed = match db::delete_provider_with_credential(&state.pool, &id).await {
        Ok(b) => b,
        Err(e) => return db_error(e),
    };
    if !removed {
        return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider");
    }
    let serialized = CUSTOM_DISCOVERY.lock().await;
    if let Err(e) = db::delete_custom_discovery(&state.pool, &id).await {
        tracing::warn!(error = %e, "failed to drop custom provider discovery meta");
    }
    drop(serialized);
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    StatusCode::NO_CONTENT.into_response()
}

async fn add_model(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(provider_id): Path<String>,
    Json(body): Json<AddModelRequest>,
) -> Response {
    if let Err(resp) = reject_if_managed(&state, &provider_id, ManagedAccess::Edit).await {
        return resp;
    }
    let model_id = body.model_id.trim();
    if let Err(resp) = require_non_empty("model_id", model_id) {
        return resp;
    }
    // `::` is the genai namespace separator; would break the routing key.
    if model_id.contains("::") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_model_id",
            "model_id must not contain '::'",
        );
    }
    if let Err(resp) = require_non_empty("display_label", &body.display_label) {
        return resp;
    }
    let id = match db::insert_custom_model_checked(
        &state.pool,
        &state.config,
        &provider_id,
        model_id,
        body.display_label.trim(),
        body.tier_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )
    .await
    {
        Ok(id) => id,
        // UNIQUE(provider_id, model_id) violation → 409.
        Err(db::CustomModelMutationError::Sqlx(sqlx::Error::Database(dbe)))
            if dbe.is_unique_violation() =>
        {
            return error_response(
                StatusCode::CONFLICT,
                "duplicate_model",
                "that model_id is already registered for this provider",
            );
        }
        Err(e) => return model_mutation_error(e),
    };
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response()
}

async fn remove_model(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
) -> Response {
    match db::get_custom_model_provider_id(&state.pool, &id).await {
        Ok(Some(provider_id)) => {
            if let Err(resp) = reject_if_managed(&state, &provider_id, ManagedAccess::Edit).await {
                return resp;
            }
        }
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "no such model"),
        Err(e) => return db_error(e),
    }
    let removed = match db::delete_custom_model(&state.pool, &id).await {
        Ok(b) => b,
        Err(e) => return db_error(e),
    };
    if !removed {
        return error_response(StatusCode::NOT_FOUND, "not_found", "no such model");
    }
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Serialize)]
struct TestResponse {
    ok: bool,
    status: Option<u16>,
    /// Model ids parsed from an OpenAI-shaped `/v1/models` response, if any.
    models: Vec<String>,
    error: Option<String>,
}

/// Calls GET {base}models — validates base_url+key and discovers model ids
/// (connection test + add-provider step). Non-200 is reported, not fatal.
async fn test_provider(
    State(_state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Json(body): Json<TestRequest>,
) -> Response {
    if let Err(resp) = validate_base_url(body.base_url.trim()).await {
        return resp;
    }
    let listing = guarded_listing(
        body.base_url.trim(),
        Some(body.api_key.trim()),
        std::time::Duration::from_secs(10),
    )
    .await;
    let out = match listing {
        Ok((status, bytes)) => {
            let ok = (200..300).contains(&status);
            TestResponse {
                ok,
                status: Some(status),
                models: if ok {
                    parse_model_ids(&bytes).unwrap_or_default()
                } else {
                    Vec::new()
                },
                error: (!ok).then(|| format!("provider returned HTTP {status}")),
            }
        }
        Err(e) => TestResponse {
            ok: false,
            status: None,
            models: Vec::new(),
            error: Some(e),
        },
    };
    Json(out).into_response()
}

/// Largest models listing read; a bigger one fails the fetch.
const MAX_LISTING_BYTES: usize = 8 * 1024 * 1024;

/// Wire protocols whose providers list models at OpenAI's `GET models`.
fn lists_models(wire_protocol: &str) -> bool {
    matches!(wire_protocol, "openai" | "openai_resp")
}

/// `GET {base}models`, re-checked against the SSRF guard at request time and
/// pinned to the checked addresses. Any HTTP status is `Ok((status, body))`.
async fn guarded_listing(
    base_url: &str,
    key: Option<&str>,
    timeout: std::time::Duration,
) -> Result<(u16, Vec<u8>), String> {
    let url = format!("{}models", normalize_base_url(base_url));
    let addrs = ssrf_guard::validate_url_resolving_async(&url, &ssrf_guard::HostGrants::none())
        .await
        .map_err(|e| format!("URL rejected at request time: {e}"))?;
    pinned_listing(&url, key, &addrs, timeout).await
}

/// The listing request itself, connecting only to `addrs`; body capped at
/// [`MAX_LISTING_BYTES`].
async fn pinned_listing(
    url: &str,
    key: Option<&str>,
    addrs: &[std::net::IpAddr],
    timeout: std::time::Duration,
) -> Result<(u16, Vec<u8>), String> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    let client = ssrf_guard::pin_resolution(builder, url, addrs)
        .build()
        .map_err(|e| format!("HTTP client init failed: {}", e.without_url()))?;
    let mut request = client.get(url);
    if let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.bearer_auth(key);
    }
    let mut resp = request
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let too_large = || format!("models listing exceeds {} MB", MAX_LISTING_BYTES >> 20);
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_LISTING_BYTES as u64)
    {
        return Err(too_large());
    }
    let status = resp.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if bytes.len() + chunk.len() > MAX_LISTING_BYTES {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

/// A provider's listed ids plus the input modalities any of them reported.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Listing {
    pub ids: Vec<String>,
    pub input_modalities: std::collections::BTreeMap<String, crate::media_capabilities::Modalities>,
}

/// OpenAI-shaped `data[].id` values in listing order, duplicates and `::`
/// ids dropped. A body that lists nothing is an error, never an empty set.
fn parse_listing(bytes: &[u8]) -> Result<Listing, String> {
    let body: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| "models response is not JSON".to_string())?;
    let data = body
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or("models response has no data list")?;
    let mut listing = Listing::default();
    let mut seen = std::collections::HashSet::new();
    for model in data {
        let Some(id) = model.get("id").and_then(|i| i.as_str()).map(str::trim) else {
            continue;
        };
        if id.is_empty() || id.contains("::") || !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(modalities) = crate::model_discovery::reported_modalities(model) {
            listing.input_modalities.insert(id.to_string(), modalities);
        }
        listing.ids.push(id.to_string());
    }
    if listing.ids.is_empty() {
        return Err("provider listed no models".into());
    }
    Ok(listing)
}

fn parse_model_ids(bytes: &[u8]) -> Result<Vec<String>, String> {
    parse_listing(bytes).map(|listing| listing.ids)
}

/// Lists a provider's models with an optional bearer key. Non-2xx,
/// transport, guard and parse failures are `Err`.
async fn fetch_listing(base_url: &str, key: Option<&str>) -> Result<Listing, String> {
    let (status, bytes) =
        guarded_listing(base_url, key, std::time::Duration::from_secs(20)).await?;
    if !(200..300).contains(&status) {
        return Err(format!("provider returned HTTP {status}"));
    }
    parse_listing(&bytes)
}

/// Serializes read→write of discovery meta against provider deletion.
static CUSTOM_DISCOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Why a listing was not recorded.
#[derive(Debug)]
pub(crate) enum RecordError {
    /// The provider was deleted while its listing was in flight.
    Gone,
    Failed(String),
}

/// Records a successful, non-empty listing fetched from `base_url` over the
/// stored meta. Retired ids stay remembered only while the provider still
/// registers them; a listing from a since-edited base_url is refused.
pub(crate) async fn record_custom_discovery(
    pool: &db::SqlitePool,
    provider_id: &str,
    base_url: &str,
    listing: Listing,
) -> Result<(crate::model_discovery::DiscoveryMeta, bool), RecordError> {
    let Listing {
        ids: fetched,
        input_modalities,
    } = listing;
    let base_url = normalize_base_url(base_url);
    let failed = |e: sqlx::Error| RecordError::Failed(e.to_string());
    if fetched.is_empty() {
        return Err(RecordError::Failed("provider listed no models".into()));
    }
    let _serialized = CUSTOM_DISCOVERY.lock().await;
    let Some(provider) = db::get_custom_provider(pool, provider_id)
        .await
        .map_err(failed)?
    else {
        return Err(RecordError::Gone);
    };
    if normalize_base_url(&provider.base_url) != base_url {
        return Err(RecordError::Failed(
            "provider base_url changed during discovery".into(),
        ));
    }
    let registered: std::collections::HashSet<String> = db::list_custom_models(pool, provider_id)
        .await
        .map_err(failed)?
        .into_iter()
        .map(|m| m.model_id)
        .collect();
    let prior = db::get_custom_discovery(pool, provider_id)
        .await
        .map_err(failed)?;
    let previous = prior.as_ref().map(|m| m.models.clone()).unwrap_or_default();
    let changed = prior.is_none()
        || previous != fetched
        || prior.as_ref().map(|m| &m.input_modalities) != Some(&input_modalities)
        || prior.as_ref().and_then(|m| m.base_url.as_deref()) != Some(base_url.as_str());
    let mut next = crate::model_discovery::DiscoveryMeta::advance(
        prior.as_ref(),
        &previous,
        &fetched,
        chrono::Utc::now().timestamp(),
        |id| registered.contains(id),
    );
    next.models = fetched;
    next.input_modalities = input_modalities;
    next.base_url = Some(base_url);
    db::set_custom_discovery(pool, provider_id, &next)
        .await
        .map_err(failed)?;
    Ok((next, changed))
}

/// Lists the provider's models with its stored key and records the result;
/// nothing is enabled or removed. 502 keeps the previous result.
async fn discover_models(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
) -> Response {
    let endpoint = match db::get_custom_provider_endpoint(&state.pool, &state.credential_key, &id)
        .await
    {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider"),
        Err(e) => return model_mutation_error(e),
    };
    if !lists_models(&endpoint.wire_protocol) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "discovery_unsupported",
            "only OpenAI-protocol providers list their models; add model IDs by hand",
        );
    }
    if let Err(resp) = validate_base_url(&endpoint.base_url).await {
        return resp;
    }
    let fetched = match fetch_listing(&endpoint.base_url, endpoint.key.as_deref()).await {
        Ok(listing) => listing,
        Err(e) => return error_response(StatusCode::BAD_GATEWAY, "discovery_failed", &e),
    };
    match record_custom_discovery(&state.pool, &id, &endpoint.base_url, fetched).await {
        Ok((meta, changed)) => {
            if changed {
                // Reported modalities live on the override entries.
                if let Err(e) = rebuild_and_swap(&state).await {
                    return db_error(e);
                }
                emit_models_updated(&state);
            }
            Json(serde_json::json!({
                "changed": changed,
                "discovery": DiscoveryView::from(meta),
            }))
            .into_response()
        }
        Err(RecordError::Gone) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "no such provider")
        }
        Err(RecordError::Failed(e)) => {
            error_response(StatusCode::BAD_GATEWAY, "discovery_failed", &e)
        }
    }
}

/// Upper bound on one batch; a discovered catalog fits well inside it.
const MAX_BATCH: usize = 5000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest {
    #[serde(default)]
    add: Vec<String>,
    #[serde(default)]
    remove: Vec<String>,
}

/// Adds and removes many models in one transaction with one rebuild, event
/// and tier heal; removal unpins exactly like `DELETE /custom-models/{id}`.
async fn batch_models(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(provider_id): Path<String>,
    Json(body): Json<BatchRequest>,
) -> Response {
    let add: Vec<String> = body.add.iter().map(|m| m.trim().to_string()).collect();
    let remove: Vec<String> = body.remove.iter().map(|m| m.trim().to_string()).collect();
    if add.len() + remove.len() > MAX_BATCH {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_batch",
            &format!("at most {MAX_BATCH} models per batch"),
        );
    }
    for model_id in add.iter().chain(&remove) {
        if model_id.is_empty() || model_id.contains("::") {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_model_id",
                "model_id must be non-empty and must not contain '::'",
            );
        }
    }
    let mut seen = std::collections::HashSet::new();
    if !add.iter().chain(&remove).all(|m| seen.insert(m.as_str())) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_batch",
            "each model_id may appear once across add and remove",
        );
    }
    if let Err(failure) =
        db::apply_custom_model_batch(&state.pool, &state.config, &provider_id, &add, &remove).await
    {
        return batch_error(failure);
    }
    if let Err(e) = rebuild_and_swap(&state).await {
        return db_error(e);
    }
    emit_models_updated(&state);
    super::heal_broken_tiers(&state).await;
    Json(serde_json::json!({ "added": add.len(), "removed": remove.len() })).into_response()
}

/// Like [`model_mutation_error`], naming the model that failed the batch.
fn batch_error(failure: db::BatchFailure) -> Response {
    use db::CustomModelMutationError::*;
    let Some(model_id) = failure.model_id else {
        return model_mutation_error(failure.error);
    };
    let (status, code) = match &failure.error {
        NameTaken => (StatusCode::CONFLICT, "genai_name_taken"),
        NameReserved => (StatusCode::CONFLICT, "genai_name_reserved"),
        Duplicate => (StatusCode::CONFLICT, "duplicate_model"),
        MissingModel => (StatusCode::NOT_FOUND, "not_found"),
        _ => return model_mutation_error(failure.error),
    };
    error_response(status, code, &format!("{model_id}: {}", failure.error))
}

fn model_mutation_error(error: db::CustomModelMutationError) -> Response {
    use db::CustomModelMutationError::*;
    match error {
        Sqlx(e) => db_error(e),
        NotFound => error_response(StatusCode::NOT_FOUND, "not_found", "no such provider"),
        Managed => error_response(StatusCode::CONFLICT, "provider_managed", &error.to_string()),
        NameTaken => error_response(StatusCode::CONFLICT, "genai_name_taken", &error.to_string()),
        NameReserved => error_response(
            StatusCode::CONFLICT,
            "genai_name_reserved",
            &error.to_string(),
        ),
        Duplicate => error_response(StatusCode::CONFLICT, "duplicate_model", &error.to_string()),
        MissingModel => error_response(StatusCode::NOT_FOUND, "not_found", &error.to_string()),
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use crate::media_capabilities::Modalities;

    async fn pool() -> db::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        pool
    }

    async fn serve(status: u16, body: serde_json::Value) -> (String, Arc<Mutex<Vec<String>>>) {
        let auth = Arc::new(Mutex::new(Vec::new()));
        let seen = auth.clone();
        let app = axum::Router::new().route(
            "/v1/models",
            get(move |headers: axum::http::HeaderMap| {
                let seen = seen.clone();
                let body = body.clone();
                async move {
                    let value = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push(value);
                    (StatusCode::from_u16(status).unwrap(), Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1/"), auth)
    }

    use std::sync::{Arc, Mutex};

    /// Runs `body` with the SSRF loopback bypass set (`true`) or cleared.
    fn with_bypass<T>(bypass: bool, body: impl std::future::Future<Output = T>) -> T {
        let _env = ssrf_guard::tests::env_guard();
        // SAFETY: env mutation; every env-touching test holds the ENV_LOCK.
        unsafe {
            if bypass {
                std::env::set_var(ssrf_guard::TEST_BYPASS_ENV, "1");
            } else {
                std::env::remove_var(ssrf_guard::TEST_BYPASS_ENV);
            }
        }
        let out = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(body);
        // SAFETY: as above.
        unsafe { std::env::remove_var(ssrf_guard::TEST_BYPASS_ENV) };
        out
    }

    async fn serve_raw(body: Vec<u8>) -> String {
        let app = axum::Router::new().route("/v1/models", get(move || async move { body }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/v1/")
    }

    const BASE: &str = "https://1.1.1.1/v1/";

    fn listed(ids: &[&str]) -> Listing {
        Listing {
            ids: ids.iter().map(|id| id.to_string()).collect(),
            input_modalities: Default::default(),
        }
    }

    async fn provider(pool: &db::SqlitePool) -> String {
        let key = crate::credentials::CredentialKey::from_secret("discovery-tests");
        db::insert_custom_provider(pool, &key, "P", BASE, "openai", None)
            .await
            .unwrap()
    }

    #[test]
    fn fetch_sends_the_stored_key_and_dedupes_in_listing_order() {
        with_bypass(true, async {
            let body = serde_json::json!({"data": [{"id": "b"}, {"id": "a"}, {"id": "b"}, {"id": "x::y"}, {"id": " "}]});
            let (url, auth) = serve(200, body).await;
            assert_eq!(
                fetch_listing(&url, Some("sk-test")).await.unwrap().ids,
                ["b", "a"]
            );
            assert_eq!(fetch_listing(&url, None).await.unwrap().ids, ["b", "a"]);
            assert_eq!(*auth.lock().unwrap(), ["Bearer sk-test", ""]);
            let (failing, _) = serve(401, serde_json::json!({})).await;
            assert!(fetch_listing(&failing, Some("bad")).await.is_err());
        });
    }

    #[test]
    fn fetch_rechecks_the_guard_so_a_loopback_host_is_refused() {
        with_bypass(false, async {
            let (url, auth) = serve(200, serde_json::json!({"data": [{"id": "a"}]})).await;
            let rebound = url.replace("127.0.0.1", "localhost");
            let error = fetch_listing(&rebound, Some("sk")).await.unwrap_err();
            assert!(error.contains("URL rejected at request time"), "{error}");
            assert!(auth.lock().unwrap().is_empty(), "no request may leave");
        });
    }

    #[tokio::test]
    async fn listing_connects_only_to_the_checked_addresses() {
        let (url, _) = serve(200, serde_json::json!({"data": [{"id": "a"}]})).await;
        let port = url.split(':').nth(2).unwrap().split('/').next().unwrap();
        let pinned = format!("http://rebound.invalid:{port}/v1/models");
        let loopback = [std::net::IpAddr::from([127, 0, 0, 1])];
        let timeout = std::time::Duration::from_secs(5);
        let (status, bytes) = pinned_listing(&pinned, None, &loopback, timeout)
            .await
            .expect("the pin routes the unresolvable host to the checked address");
        assert_eq!(status, 200);
        assert_eq!(parse_model_ids(&bytes).unwrap(), ["a"]);
    }

    #[test]
    fn oversized_listing_fails_instead_of_buffering() {
        with_bypass(true, async {
            let mut body = br#"{"data":[{"id":"a"}],"pad":""#.to_vec();
            body.resize(MAX_LISTING_BYTES + 16, b'x');
            body.extend_from_slice(br#""}"#);
            let url = serve_raw(body).await;
            let error = fetch_listing(&url, None).await.unwrap_err();
            assert!(error.contains("exceeds 8 MB"), "{error}");
        });
    }

    #[test]
    fn listings_without_models_are_errors_not_empty_sets() {
        for body in [
            &b"{}"[..],
            br#"{"data": []}"#,
            br#"{"data": [{"id": "x::y"}]}"#,
            b"<html>",
        ] {
            assert!(
                parse_model_ids(body).is_err(),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        assert!(lists_models("openai") && lists_models("openai_resp"));
        assert!(!lists_models("anthropic") && !lists_models("gemini"));
    }

    #[tokio::test]
    async fn record_marks_additions_retires_registered_drops_and_refuses_empty() {
        let pool = pool().await;
        let id = provider(&pool).await;
        db::insert_custom_model(&pool, &id, "b", "b", None)
            .await
            .unwrap();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(matches!(
            record_custom_discovery(&pool, &id, BASE, Listing::default()).await,
            Err(RecordError::Failed(_))
        ));
        let (first, changed) = record_custom_discovery(&pool, &id, BASE, listed(&["a", "b", "z"]))
            .await
            .unwrap();
        assert!(changed && first.new_models.is_empty());
        let (second, changed) = record_custom_discovery(&pool, &id, BASE, listed(&["a", "c"]))
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(
            second.seen,
            ids(&["a", "b", "c"]),
            "unregistered z is pruned"
        );
        let view = DiscoveryView::from(second);
        assert_eq!(view.models, ids(&["a", "c"]));
        assert_eq!(view.new_models, ids(&["c"]));
        assert_eq!(view.retired, ids(&["b"]));
        let (_, changed) = record_custom_discovery(&pool, &id, BASE, listed(&["a", "c"]))
            .await
            .unwrap();
        assert!(!changed);
        assert!(
            record_custom_discovery(&pool, &id, BASE, Listing::default())
                .await
                .is_err()
        );
        let kept = db::get_custom_discovery(&pool, &id).await.unwrap().unwrap();
        assert_eq!(kept.models, ids(&["a", "c"]));
        assert_eq!(kept.new_models, ids(&["c"]));
    }

    fn openrouter_page() -> serde_json::Value {
        let model = |id: &str, modalities: &[&str]| {
            serde_json::json!({
                "id": id,
                "architecture": {
                    "modality": "text->text",
                    "input_modalities": modalities,
                    "output_modalities": ["text"],
                },
                "supported_parameters": ["tools"],
            })
        };
        serde_json::json!({"data": [
            model("anthropic/claude-sonnet-4.5", &["text", "image", "file"]),
            model("meta-llama/llama-3.1-8b-instruct", &["text"]),
            model("vendor/vision", &["Image", "text", "hologram", "image"]),
            {"id": "vendor/flat", "input_modalities": ["file"]},
            {"id": "vendor/silent"},
        ]})
    }

    fn names(image: bool, pdf: bool, audio: bool) -> Modalities {
        Modalities {
            image: Some(image),
            pdf: Some(pdf),
            audio: Some(audio),
        }
    }

    #[test]
    fn openrouter_listing_reports_input_modalities_per_model() {
        with_bypass(true, async {
            let (url, _) = serve(200, openrouter_page()).await;
            let listing = fetch_listing(&url, Some("sk-or")).await.unwrap();
            assert_eq!(listing.ids.len(), 5);
            let reported = |id: &str| listing.input_modalities.get(id).copied();
            assert_eq!(
                reported("anthropic/claude-sonnet-4.5"),
                Some(names(true, true, false))
            );
            assert_eq!(
                reported("meta-llama/llama-3.1-8b-instruct"),
                Some(names(false, false, false))
            );
            assert_eq!(reported("vendor/vision"), Some(names(true, false, false)));
            assert_eq!(reported("vendor/flat"), Some(names(false, true, false)));
            assert_eq!(reported("vendor/silent"), None);
        });
    }

    #[test]
    fn mistral_audio_flag_never_sends_native_audio() {
        use crate::media_capabilities::supports_native;
        with_bypass(true, async {
            // docs.mistral.ai ModelCapabilities: vision, audio, ocr, …
            let page = serde_json::json!({"object": "list", "data": [
                {"id": "voxtral-small", "capabilities": {"vision": false, "audio": true}},
            ]});
            let (url, _) = serve(200, page).await;
            let listing = fetch_listing(&url, None).await.unwrap();
            let report = listing.input_modalities["voxtral-small"];
            assert_eq!(report.audio, None);
            let target = crate::media_capabilities::MediaTarget {
                model: "openai::voxtral-small",
                reported: report,
                user: Modalities::default(),
            };
            assert!(!supports_native(target, "audio/mpeg"));
            assert!(!supports_native(target, "audio/wav"));
        });
    }

    #[test]
    fn subq_listing_reports_nothing_so_overrides_decide() {
        with_bypass(true, async {
            // docs.subq.ai models API: id, name, object, created, owned_by.
            let page = serde_json::json!({"object": "list", "data": [
                {"id": "subq-savant-1.4", "name": "SubQ Savant 1.4", "object": "model",
                 "created": 0, "owned_by": "subquadratic"},
            ]});
            let (url, _) = serve(200, page).await;
            let listing = fetch_listing(&url, None).await.unwrap();
            assert_eq!(listing.ids, ["subq-savant-1.4"]);
            assert!(listing.input_modalities.is_empty());
        });
    }

    async fn override_targets(
        pool: &db::SqlitePool,
        provider_id: &str,
        model_ids: &[&str],
    ) -> crate::config::ModelOverridesMap {
        let key = crate::credentials::CredentialKey::from_secret("discovery-tests");
        for id in model_ids {
            db::insert_custom_model(pool, provider_id, id, id, None)
                .await
                .unwrap();
        }
        let mut map = crate::config::build_models_overrides(
            &crate::config::Config::default().merged_models(),
        );
        let custom = db::list_custom_model_overrides(pool, &key, true)
            .await
            .unwrap();
        crate::config::overlay_custom_models(&mut map, custom);
        map
    }

    #[test]
    fn recorded_modalities_reach_the_override_entries_media_decisions_read() {
        use crate::config::ModelOverride;
        use crate::media_capabilities::{supports_images, supports_native};
        with_bypass(true, async {
            let pool = pool().await;
            let id = provider(&pool).await;
            let (url, _) = serve(200, openrouter_page()).await;
            let listing = fetch_listing(&url, None).await.unwrap();
            let (meta, changed) = record_custom_discovery(&pool, &id, BASE, listing)
                .await
                .unwrap();
            assert!(changed);
            assert_eq!(meta.input_modalities.len(), 4);
            let map = override_targets(
                &pool,
                &id,
                &[
                    "anthropic/claude-sonnet-4.5",
                    "meta-llama/llama-3.1-8b-instruct",
                    "vendor/vision",
                    "vendor/silent",
                ],
            )
            .await;
            let target = |name| ModelOverride::media_target(&map, name);
            let sonnet = target("openai::anthropic/claude-sonnet-4.5");
            assert!(supports_images(sonnet));
            assert!(supports_native(sonnet, "application/pdf"));
            let llama = target("openai::meta-llama/llama-3.1-8b-instruct");
            assert!(!supports_images(llama));
            assert!(!supports_native(llama, "application/pdf"));
            let vision = target("openai::vendor/vision");
            assert!(supports_images(vision));
            assert!(!supports_native(vision, "application/pdf"));
            let silent = target("openai::vendor/silent");
            assert!(silent.reported.is_unset());
            assert!(!supports_images(silent));
        });
    }

    #[tokio::test]
    async fn builtin_entries_keep_the_static_table_over_a_custom_report() {
        use crate::media_capabilities::{supports_images, supports_native};
        let pool = pool().await;
        let id = provider(&pool).await;
        let listing = Listing {
            ids: vec!["kimi-k3".into()],
            input_modalities: [("kimi-k3".to_string(), Modalities::from_names(&["text"]))].into(),
        };
        record_custom_discovery(&pool, &id, BASE, listing)
            .await
            .unwrap();
        let map = override_targets(&pool, &id, &["kimi-k3"]).await;
        let kimi = crate::config::ModelOverride::media_target(&map, "openai::kimi-k3");
        assert!(kimi.reported.is_unset(), "the built-in entry owns the name");
        assert!(supports_images(kimi));
        assert!(!supports_native(kimi, "application/pdf"));
    }

    #[tokio::test]
    async fn stored_meta_without_modalities_reads_as_unreported() {
        let pool = pool().await;
        let id = provider(&pool).await;
        let legacy = r#"{"discovered_at":7,"models":["anthropic/claude-sonnet-4.5"],"new_models":[],"seen":["anthropic/claude-sonnet-4.5"]}"#;
        let meta: crate::model_discovery::DiscoveryMeta = serde_json::from_str(legacy).unwrap();
        assert!(meta.input_modalities.is_empty());
        assert!(!serde_json::to_string(&meta)
            .unwrap()
            .contains("input_modalities"));
        db::set_custom_discovery(&pool, &id, &meta).await.unwrap();
        let map = override_targets(&pool, &id, &["anthropic/claude-sonnet-4.5"]).await;
        let target =
            crate::config::ModelOverride::media_target(&map, "openai::anthropic/claude-sonnet-4.5");
        assert!(target.reported.is_unset());
        assert!(!crate::media_capabilities::supports_images(target));
    }

    #[tokio::test]
    async fn a_modalities_only_change_counts_as_changed() {
        let pool = pool().await;
        let id = provider(&pool).await;
        let listing = |modalities: &[&str]| Listing {
            ids: vec!["m".into()],
            input_modalities: [("m".to_string(), Modalities::from_names(modalities))].into(),
        };
        record_custom_discovery(&pool, &id, BASE, listing(&["text"]))
            .await
            .unwrap();
        let (_, changed) = record_custom_discovery(&pool, &id, BASE, listing(&["text"]))
            .await
            .unwrap();
        assert!(!changed);
        let (meta, changed) =
            record_custom_discovery(&pool, &id, BASE, listing(&["text", "image"]))
                .await
                .unwrap();
        assert!(changed);
        assert_eq!(meta.input_modalities["m"], names(true, false, false));
        let moved = record_custom_discovery(&pool, &id, "https://9.9.9.9/v1/", listed(&["m"]));
        assert!(matches!(moved.await, Err(RecordError::Failed(_))));
    }

    #[tokio::test]
    async fn a_listing_for_a_deleted_provider_is_not_recorded() {
        let pool = pool().await;
        let result = record_custom_discovery(&pool, "gone", BASE, listed(&["a"])).await;
        assert!(matches!(result, Err(RecordError::Gone)));
        assert!(db::get_custom_discovery(&pool, "gone")
            .await
            .unwrap()
            .is_none());
    }
}
