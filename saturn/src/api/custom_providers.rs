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
fn validate_base_url(raw: &str) -> Result<(), Response> {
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
    if let Err(e) = ssrf_guard::validate_url_for_ssrf(raw, &ssrf_guard::HostGrants::none()) {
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
    let merged = state.config.merged_models();
    let mut map = crate::config::build_models_overrides(&merged);
    let custom = db::list_custom_model_overrides(
        &state.pool,
        &state.credential_key,
        state.config.selfhost.codex_oauth,
    )
    .await?;
    crate::config::overlay_custom_models(&mut map, custom);
    let mut guard = state
        .models_overrides
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = map;
    Ok(())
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
        out.push(ProviderResponse {
            id: p.id,
            display_name: p.display_name,
            base_url: p.base_url,
            wire_protocol: p.wire_protocol,
            has_key,
            created_at: p.created_at,
            managed_by: p.managed_by,
            models,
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
    if let Err(resp) = validate_base_url(body.base_url.trim()) {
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
    // Renaming the wire protocol re-mints every genai name this provider
    // offers; landing on another provider's makes the override winner an
    // ordering accident, and against a managed row that misbills.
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
    if let Err(resp) = validate_base_url(body.base_url.trim()) {
        return resp;
    }
    // Same hazard against the built-in/operator entries, which win the
    // override slot: the re-minted name would spend their key, not this row's.
    // Only on an actual rename — a row already holding a reserved name must
    // stay editable, or its key can never be rotated.
    let renaming = db::get_custom_provider(&state.pool, &id)
        .await
        .map(|p| p.is_some_and(|p| p.wire_protocol != body.wire_protocol));
    match renaming {
        Ok(true) => match db::list_custom_models(&state.pool, &id).await {
            Ok(models) => {
                for m in &models {
                    let renamed = format!("{}::{}", body.wire_protocol, m.model_id);
                    if state.config.genai_name_is_reserved(&renamed) {
                        return error_response(
                            StatusCode::CONFLICT,
                            "genai_name_reserved",
                            "a built-in or operator-configured model already uses one of these names",
                        );
                    }
                }
            }
            Err(e) => return db_error(e),
        },
        Ok(false) => {}
        Err(e) => return db_error(e),
    }
    let api_key = body
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let base_url = normalize_base_url(body.base_url.trim());
    let updated = match db::update_custom_provider(
        &state.pool,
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
        Err(e) => return db_error(e),
    };
    if !updated {
        return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider");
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
    // 404 (not FK error) when the provider doesn't exist.
    let provider = match db::get_custom_provider(&state.pool, &provider_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider"),
        Err(e) => return db_error(e),
    };
    // A built-in or operator entry keeps the override slot, so this row would
    // never dispatch — it would silently spend that entry's key instead.
    let genai_name = format!("{}::{}", provider.wire_protocol, model_id);
    if state.config.genai_name_is_reserved(&genai_name) {
        return error_response(
            StatusCode::CONFLICT,
            "genai_name_reserved",
            "a built-in or operator-configured model already uses that name",
        );
    }
    // Two providers minting one `<wire>::<model>` leaves the override map's
    // winner to row order — and if one is OAuth-managed, the loser's traffic
    // bills the wrong account.
    match db::genai_name_taken_elsewhere(&state.pool, &provider_id, model_id).await {
        Ok(true) => {
            return error_response(
                StatusCode::CONFLICT,
                "genai_name_taken",
                "another provider already registers this model under the same wire protocol",
            )
        }
        Ok(false) => {}
        Err(e) => return db_error(e),
    }
    let id = match db::insert_custom_model(
        &state.pool,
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
        Err(sqlx::Error::Database(dbe)) if dbe.is_unique_violation() => {
            return error_response(
                StatusCode::CONFLICT,
                "duplicate_model",
                "that model_id is already registered for this provider",
            );
        }
        Err(e) => return db_error(e),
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
    if let Err(resp) = validate_base_url(body.base_url.trim()) {
        return resp;
    }
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return db_error_like("client_build_failed", &e.to_string()),
    };
    let url = format!("{}models", normalize_base_url(body.base_url.trim()));
    let resp = client
        .get(&url)
        .bearer_auth(body.api_key.trim())
        .send()
        .await;
    let out = match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let ok = (200..300).contains(&status);
            let models = if ok {
                let body: serde_json::Value = r.json().await.unwrap_or(serde_json::Value::Null);
                body.get("data")
                    .and_then(|d| d.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(String::from))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            TestResponse {
                ok,
                status: Some(status),
                models,
                error: (!ok).then(|| format!("provider returned HTTP {status}")),
            }
        }
        Err(e) => TestResponse {
            ok: false,
            status: None,
            models: Vec::new(),
            error: Some(e.to_string()),
        },
    };
    Json(out).into_response()
}

/// 500 helper for non-DB failure paths.
fn db_error_like(code: &str, msg: &str) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, code, msg)
}
