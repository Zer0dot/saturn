//! `GET /api/v1/models` — model registry endpoint.
//!
//! Returns built-in aliases (`BUILTIN_MODELS`) plus DB-backed custom models;
//! custom `id` is the full genai name, used verbatim as an agent's `model`.
//! Dispatchability reads in-memory `ProviderKeys` only, never `std::env`,
//! to close a prompt-injection path via provider env vars.

use super::{db_error, AppState};
use crate::config::BUILTIN_MODELS;
use crate::db;
use crate::provider_keys::ProviderName;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};

pub fn routes() -> Router<AppState> {
    Router::new().route("/models", get(get_models))
}

#[derive(serde::Serialize)]
struct ModelEntry {
    id: String,
    genai_name: String,
    provider: String,
    label: String,
    /// Display grouping for the picker (provider family or custom name).
    group: String,
    /// Stable custom-provider id backing this entry; `None` for built-ins.
    /// Clients group custom rows by this id so same-named or renamed providers
    /// stay separate.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    /// `builtin` | `custom`.
    source: &'static str,
    /// Display tier hint (`cheap`|`normal`|`powerful`); distinct from `[tiers]`.
    tier_hint: Option<String>,
    /// Featured in the picker's "Recommended" section.
    recommended: bool,
    /// `true` = floating tier shortcut (always-latest); `false` = pinned
    /// concrete version or a custom model.
    is_alias: bool,
    dispatchable: bool,
}

/// Human-facing group label for a built-in model's BYOK provider.
fn provider_group_label(p: ProviderName) -> &'static str {
    match p {
        ProviderName::Anthropic => "Anthropic",
        ProviderName::OpenAI => "OpenAI",
        ProviderName::Groq => "Groq",
        ProviderName::Gemini => "Gemini",
        ProviderName::Cohere => "Cohere",
        ProviderName::Xai => "xAI",
        ProviderName::DeepSeek => "DeepSeek",
        ProviderName::Moonshot => "Moonshot",
    }
}

async fn get_models(State(state): State<AppState>) -> Response {
    // Scoped so the read guard drops before the `.await` below.
    let mut models: Vec<ModelEntry> = {
        let guard = state
            .provider_keys
            .read()
            .unwrap_or_else(|p| p.into_inner());
        BUILTIN_MODELS
            .iter()
            .map(|m| ModelEntry {
                id: m.id.to_string(),
                genai_name: m.genai_name.to_string(),
                provider: m.provider.as_str().to_string(),
                label: m.label.to_string(),
                group: provider_group_label(m.provider).to_string(),
                provider_id: None,
                source: "builtin",
                tier_hint: m.tier_hint.map(String::from),
                recommended: m.recommended,
                is_alias: m.is_alias,
                dispatchable: guard.get(m.provider).is_some(),
            })
            .collect()
    };

    match db::list_custom_models_for_discovery(&state.pool).await {
        Ok(rows) => {
            for row in rows {
                models.push(ModelEntry {
                    id: row.genai_name.clone(),
                    genai_name: row.genai_name,
                    provider: "custom".to_string(),
                    label: row.label,
                    group: row.group,
                    provider_id: Some(row.provider_id),
                    source: "custom",
                    tier_hint: row.tier_hint,
                    recommended: false,
                    is_alias: false,
                    dispatchable: row.has_key,
                });
            }
        }
        Err(e) => return db_error(e),
    }

    Json(serde_json::json!({ "models": models })).into_response()
}
