//! Custom LLM provider API — end-user-defined, OpenAI-compatible providers
//! (OpenCode Zen, OpenRouter, Together, …) registered at runtime and hot-
//! reloaded into the genai resolver. All routes are gated by the standard
//! session middleware via the `authed` merge in `api/mod.rs`.
//!
//! - `GET    /api/v1/custom-providers`                  — list providers + their models.
//! - `POST   /api/v1/custom-providers`                  — create a provider.
//! - `PUT    /api/v1/custom-providers/{id}`             — update a provider.
//! - `DELETE /api/v1/custom-providers/{id}`             — delete a provider (models cascade).
//! - `POST   /api/v1/custom-providers/{id}/models`      — add a model.
//! - `DELETE /api/v1/custom-models/{id}`                — delete a model.
//! - `POST   /api/v1/custom-providers/test`             — validate a base_url + key and
//!   discover models (`GET {base}models`).
//!
//! ## Security
//!
//! `base_url` is user-supplied and reaches the genai HTTP client, so every
//! create/update/test runs it through `validate_url_for_ssrf` (blocks private /
//! loopback / link-local / Fly-6PN targets) and requires `https`. The genai
//! client itself disables redirects (see `config::build_client`). The
//! API key is encrypted at rest (`db::insert_custom_provider`) and never
//! echoed back — list responses carry only a `has_key` boolean.
//!
//! ## Logging discipline
//!
//! Handlers do not log request bodies or the `api_key` field.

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

/// genai adapter namespaces a custom provider may declare. `openai` covers
/// every OpenAI-compatible `/chat/completions` gateway (the default); the
/// native protocols are accepted so a multi-protocol gateway (e.g. Zen's
/// `/messages` for Claude) can be pinned for full fidelity later.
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
    models: Vec<db::CustomModel>,
}

// --- shared helpers ---------------------------------------------------------

/// 400 for a required field that's blank after trimming. Code and message
/// derive from the field name: `invalid_<field>` / `<field> must not be empty`.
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

/// Validate a user-supplied base URL: `https` only (relaxed to allow `http`
/// loopback under the SSRF test-bypass env, matching the guard's own hatch)
/// and no private/loopback/link-local/6PN target.
///
/// `Err` is `Response` (heavy because it carries a `Body`) — boxing it would
/// cost an alloc per error path without removing the underlying Response
/// weight; the API-layer pattern is consistent across the module.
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
    if let Err(e) = ssrf_guard::validate_url_for_ssrf(raw) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "ssrf_blocked",
            &format!("base_url rejected: {e}"),
        ));
    }
    Ok(())
}

/// Recompute the override map (built-in/operator entries + DB custom models)
/// and swap it in place under the write lock so the next dispatch sees it.
/// Built-in/operator entries win on a genai-name collision (`or_insert`), so a
/// custom model can never hijack `kimi` or an operator alias.
async fn rebuild_and_swap(state: &AppState) -> Result<(), sqlx::Error> {
    let merged = state.config.merged_models();
    let mut map = crate::config::build_models_overrides(&merged);
    for (genai_name, ovr) in
        db::list_custom_model_overrides(&state.pool, &state.credential_key).await?
    {
        map.entry(genai_name).or_insert(ovr);
    }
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

/// `Err` is `Response` (heavy because it carries a `Body`) — boxing it would
/// cost an alloc per error path without removing the underlying Response
/// weight; the API-layer pattern is consistent across the module.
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

// --- handlers ---------------------------------------------------------------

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
    (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response()
}

async fn update_provider(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
    Json(body): Json<UpdateProviderRequest>,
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
    StatusCode::NO_CONTENT.into_response()
}

async fn delete_provider(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
) -> Response {
    let removed = match db::delete_custom_provider(&state.pool, &id).await {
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
    StatusCode::NO_CONTENT.into_response()
}

async fn add_model(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(provider_id): Path<String>,
    Json(body): Json<AddModelRequest>,
) -> Response {
    let model_id = body.model_id.trim();
    if let Err(resp) = require_non_empty("model_id", model_id) {
        return resp;
    }
    // `::` is the genai namespace separator — a custom model_id carrying it
    // would produce a malformed `<adapter>::<id>` routing key.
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
    match db::get_custom_provider(&state.pool, &provider_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "no such provider"),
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
    (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response()
}

async fn remove_model(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(id): Path<String>,
) -> Response {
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

/// Validate a base_url + key by calling `GET {base}models` (the OpenAI-compatible
/// discovery endpoint) and parsing the returned model ids. Doubles as the
/// connection test and the model-discovery step of the add-provider flow. A
/// non-200 or non-standard `/models` is reported, not fatal — manual model
/// entry is always allowed.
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

/// Small 500 helper for the rare non-DB failure paths in this module.
fn db_error_like(code: &str, msg: &str) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, code, msg)
}
