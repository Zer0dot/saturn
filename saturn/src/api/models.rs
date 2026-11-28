//! `GET /api/v1/models` — model registry endpoint.
//!
//! Returns built-in models (`BUILTIN_MODELS`), provider-discovered models
//! not in the registry, and DB-backed custom models; discovered/custom `id`
//! is the full genai name, used verbatim as an agent's `model`.
//! Dispatchability reads in-memory `ProviderKeys` only, never `std::env`,
//! to close a prompt-injection path via provider env vars.

use super::{db_error, AppState};
use crate::config::{model_reasoning_efforts, BUILTIN_MODELS};
use crate::db;
use crate::model_discovery::{find_discovered_for_model, id_matches_model, DiscoveredModels};
use crate::provider_keys::ProviderName;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use std::collections::HashSet;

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
    /// Stable custom-provider id backing this entry; `None` for built-ins and
    /// discovered models. Clients group custom rows by this id so same-named
    /// or renamed providers stay separate.
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_id: Option<String>,
    /// `builtin` | `discovered` | `custom`.
    source: &'static str,
    /// Display tier hint (`cheap`|`normal`|`powerful`); distinct from `[tiers]`.
    tier_hint: Option<String>,
    /// Featured in the picker's "Recommended" section.
    recommended: bool,
    dispatchable: bool,
    /// Whether Saturn sends native images for this declared model and adapter.
    supports_images: bool,
    /// Context window from provider discovery; absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_input_tokens: Option<usize>,
    /// Max output tokens from provider discovery; absent when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<usize>,
    /// Supported effort levels in canonical order; empty = not adjustable.
    reasoning_efforts: &'static [&'static str],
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
        ProviderName::Jev => "Jev",
    }
}

/// Built-in rows (metadata attached by discovered `genai_name` match) followed
/// by discovered-only rows, which group with their provider's built-ins.
fn builtin_and_discovered_entries(
    keys: &crate::provider_keys::ProviderKeys,
    discovered: &DiscoveredModels,
    claimed_names: &HashSet<String>,
) -> Vec<ModelEntry> {
    let mut models: Vec<ModelEntry> = BUILTIN_MODELS
        .iter()
        .map(|m| {
            // Live ids may be dated snapshots of the undated builtin name.
            let meta = find_discovered_for_model(discovered, m.genai_name);
            ModelEntry {
                id: m.id.to_string(),
                genai_name: m.genai_name.to_string(),
                provider: m.provider.as_str().to_string(),
                label: m.label.to_string(),
                group: provider_group_label(m.provider).to_string(),
                provider_id: None,
                source: "builtin",
                tier_hint: m.tier_hint.map(String::from),
                recommended: m.recommended,
                dispatchable: keys.get(m.provider).is_some(),
                supports_images: crate::media_capabilities::supports_images(m.genai_name),
                max_input_tokens: meta.and_then(|d| d.max_input_tokens),
                max_output_tokens: meta.and_then(|d| d.max_output_tokens),
                reasoning_efforts: model_reasoning_efforts(m.genai_name, discovered),
            }
        })
        .collect();

    for d in discovered {
        if claimed_names.contains(&d.id) {
            continue;
        }
        if BUILTIN_MODELS
            .iter()
            .any(|m| m.id == d.id || id_matches_model(&d.id, m.genai_name))
        {
            continue;
        }
        models.push(ModelEntry {
            id: d.id.clone(),
            genai_name: d.id.clone(),
            provider: d.provider.as_str().to_string(),
            label: d.display_name.clone(),
            group: provider_group_label(d.provider).to_string(),
            provider_id: None,
            source: "discovered",
            tier_hint: None,
            recommended: false,
            dispatchable: keys.get(d.provider).is_some(),
            supports_images: crate::media_capabilities::supports_images(&d.id),
            max_input_tokens: d.max_input_tokens,
            max_output_tokens: d.max_output_tokens,
            reasoning_efforts: model_reasoning_efforts(&d.id, discovered),
        });
    }
    models
}

async fn get_models(State(state): State<AppState>) -> Response {
    // A DB name owns dispatch even when its key is unusable or it is withheld.
    let mut claimed_names: HashSet<String> = state
        .models_overrides
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .keys()
        .cloned()
        .collect();
    match db::all_custom_model_names(&state.pool).await {
        Ok(names) => claimed_names.extend(names),
        Err(e) => return db_error(e),
    }

    let discovered_snapshot = state
        .discovered_models
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    // Scoped so the read guards drop before the `.await` below.
    let mut models: Vec<ModelEntry> = {
        let keys = state
            .provider_keys
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let discovered = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        builtin_and_discovered_entries(&keys, &discovered, &claimed_names)
    };

    match db::list_custom_models_for_discovery(
        &state.pool,
        state.config.selfhost.managed_providers(),
    )
    .await
    {
        Ok(rows) => {
            let overrides = state
                .models_overrides
                .read()
                .unwrap_or_else(|p| p.into_inner());
            let mut seen = HashSet::new();
            for row in rows {
                let owns_name = seen.insert(row.genai_name.clone());
                let usable = overrides
                    .get(&row.genai_name)
                    .is_some_and(|o| !o.deny && o.resolved_key.is_some());
                // A row registered before the name guard can hold a reserved
                // name; the built-in keeps the override slot, so picking it
                // would spend that entry's key instead of this provider's.
                let reserved = state.config.genai_name_is_reserved(&row.genai_name);
                let supports_images = crate::media_capabilities::supports_images(&row.genai_name);
                let reasoning_efforts =
                    model_reasoning_efforts(&row.genai_name, &discovered_snapshot);
                let limits = overrides
                    .get(&row.genai_name)
                    .filter(|_| owns_name)
                    .map(|o| o.limits)
                    .unwrap_or_default();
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
                    dispatchable: owns_name && row.has_key && usable && !reserved,
                    supports_images,
                    max_input_tokens: limits.max_input_tokens,
                    max_output_tokens: limits.max_output_tokens,
                    reasoning_efforts,
                });
            }
        }
        Err(e) => return db_error(e),
    }

    Json(serde_json::json!({ "models": models })).into_response()
}
