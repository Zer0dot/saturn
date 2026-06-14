//! `GET /api/v1/models` — model registry endpoint.
//!
//! Returns the built-in CLI-shortcut aliases (sourced from
//! `config::BUILTIN_MODELS`) plus every DB-backed custom-provider model
//! (registered via `/api/v1/custom-providers`). Each entry carries a
//! `dispatchable: bool`, a `group`/`tier_hint`/`recommended` set for the
//! grouped, hierarchical picker, and a `source` (`builtin`/`custom`).
//!
//! - **Built-in** dispatchability is a single in-memory `ProviderKeys` lookup.
//! - **Custom** dispatchability is "the owning provider has a stored key".
//!   Custom entries' `id` is the full genai name (`<adapter>::<model_id>`) —
//!   the value an agent's `model` field is set to (custom models dispatch by
//!   genai name; short-alias / tier selection is a deferred follow-on).
//!
//! **No env reads.** Built-in dispatchability never touches `std::env`, closing
//! the prompt-injection concern about provider env vars being read by a handler.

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
    /// Display grouping for the picker (provider family, or custom provider name).
    group: String,
    /// `builtin` | `custom`.
    source: &'static str,
    /// Display tier hint (`cheap`|`normal`|`powerful`), if any. Not the `[tiers]` system.
    tier_hint: Option<String>,
    /// Featured in the picker's "Recommended" section.
    recommended: bool,
    /// `true` for a floating tier shortcut (`opus`, always-latest); `false`
    /// for a pinned concrete version (`claude-opus-4-8`) or a custom model.
    is_alias: bool,
    dispatchable: bool,
}

/// Human-facing group label for a built-in model's BYOK provider. Exhaustive
/// match — adding a `ProviderName` variant forces an update here.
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
    // Built-ins: one provider-keys read covers every entry. Scoped so the
    // guard drops before the `.await` below (guard discipline).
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
                source: "builtin",
                tier_hint: m.tier_hint.map(String::from),
                recommended: m.recommended,
                is_alias: m.is_alias,
                dispatchable: guard.get(m.provider).is_some(),
            })
            .collect()
    };

    // DB-backed custom-provider models.
    match db::list_custom_models_for_discovery(&state.pool).await {
        Ok(rows) => {
            for (group, has_key, genai_name, label, tier_hint) in rows {
                models.push(ModelEntry {
                    id: genai_name.clone(),
                    genai_name,
                    provider: "custom".to_string(),
                    label,
                    group,
                    source: "custom",
                    tier_hint,
                    recommended: false,
                    is_alias: false,
                    dispatchable: has_key,
                });
            }
        }
        Err(e) => return db_error(e),
    }

    Json(serde_json::json!({ "models": models })).into_response()
}
