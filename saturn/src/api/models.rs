//! `GET /api/v1/models` — model registry endpoint.
//!
//! Returns built-in models (`BUILTIN_MODELS`), provider-discovered models
//! not in the registry, and DB-backed custom models; discovered/custom `id`
//! is the full genai name, used verbatim as an agent's `model`.
//! Dispatchability reads in-memory `ProviderKeys` only, never `std::env`,
//! to close a prompt-injection path via provider env vars.

use super::auth::CurrentUser;
use super::{db_error, error_response, AppState};
use crate::config::{model_reasoning_efforts, MediaInputs, BUILTIN_MODELS};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::media_capabilities::{Modalities, Modality, ModalityState};
use crate::model_discovery::{find_discovered_for_model, id_matches_model, DiscoveredModels};
use crate::provider_keys::ProviderName;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use std::collections::HashSet;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/models", get(get_models))
        .route("/models/input-modalities", put(put_model_modalities))
        .route(
            "/provider-keys/{provider}/models",
            get(get_provider_catalog).put(put_provider_catalog),
        )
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
    /// Effective native input per modality and where it came from.
    input_modalities: ModalitiesView,
}

#[derive(Clone, Copy, serde::Serialize)]
struct ModalitiesView {
    image: ModalityState,
    pdf: ModalityState,
    audio: ModalityState,
}

impl ModalitiesView {
    fn of(target: crate::media_capabilities::MediaTarget<'_>) -> Self {
        let [image, pdf, audio] = crate::media_capabilities::effective_modalities(target);
        Self { image, pdf, audio }
    }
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
    overrides: &crate::config::ModelOverridesMap,
    media: &MediaInputs,
) -> Vec<ModelEntry> {
    let mut models: Vec<ModelEntry> = BUILTIN_MODELS
        .iter()
        .map(|m| {
            // Live ids may be dated snapshots of the undated builtin name.
            let meta = find_discovered_for_model(discovered, m.genai_name);
            let input_modalities = ModalitiesView::of(media.target(overrides, m.genai_name));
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
                supports_images: input_modalities.image.enabled,
                max_input_tokens: meta.and_then(|d| d.max_input_tokens),
                max_output_tokens: meta.and_then(|d| d.max_output_tokens),
                reasoning_efforts: model_reasoning_efforts(m.genai_name, discovered),
                input_modalities,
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
        let input_modalities = ModalitiesView::of(media.target(overrides, &d.id));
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
            supports_images: input_modalities.image.enabled,
            max_input_tokens: d.max_input_tokens,
            max_output_tokens: d.max_output_tokens,
            reasoning_efforts: model_reasoning_efforts(&d.id, discovered),
            input_modalities,
        });
    }
    models
}

/// Names a DB custom/managed row or operator entry owns, even when its key
/// is unusable or it is withheld.
async fn claimed_names(state: &AppState) -> Result<HashSet<String>, sqlx::Error> {
    let mut claimed: HashSet<String> = state
        .models_overrides
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .keys()
        .cloned()
        .collect();
    claimed.extend(db::all_custom_model_names(&state.pool).await?);
    Ok(claimed)
}

/// A hidden model a tier names stays listed so tier pickers can render it.
fn tier_aliases(state: &AppState) -> HashSet<String> {
    let tiers = state.tiers.read().unwrap_or_else(|p| p.into_inner());
    [
        tiers.cheap_alias.clone(),
        tiers.normal_alias.clone(),
        tiers.powerful_alias.clone(),
    ]
    .into_iter()
    .collect()
}

/// Every entry `GET /models` lists, in its order.
async fn list_models(state: &AppState) -> Result<Vec<ModelEntry>, sqlx::Error> {
    let claimed_names = claimed_names(state).await?;
    let hidden = db::get_hidden_models(&state.pool).await?;
    let media = MediaInputs::load(&state.pool, &state.config).await?;
    let tiers = tier_aliases(state);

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
        let overrides = state
            .models_overrides
            .read()
            .unwrap_or_else(|p| p.into_inner());
        builtin_and_discovered_entries(
            &keys,
            &discovered_snapshot,
            &claimed_names,
            &overrides,
            &media,
        )
    };
    models.retain(|m| {
        tiers.contains(&m.id)
            || !hidden
                .get(&m.provider)
                .is_some_and(|ids| ids.contains(&m.id))
    });

    let rows = db::list_custom_models_for_discovery(
        &state.pool,
        state.config.selfhost.managed_providers(),
    )
    .await?;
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
        let input_modalities = ModalitiesView::of(media.target(&overrides, &row.genai_name));
        let reasoning_efforts = model_reasoning_efforts(&row.genai_name, &discovered_snapshot);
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
            supports_images: input_modalities.image.enabled,
            max_input_tokens: limits.max_input_tokens,
            max_output_tokens: limits.max_output_tokens,
            reasoning_efforts,
            input_modalities,
        });
    }
    Ok(models)
}

async fn get_models(State(state): State<AppState>) -> Response {
    match list_models(&state).await {
        Ok(models) => Json(serde_json::json!({ "models": models })).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ModalityEdit {
    /// A listed model's `genai_name`.
    model: String,
    #[serde(default)]
    image: Option<bool>,
    #[serde(default)]
    pdf: Option<bool>,
    #[serde(default)]
    audio: Option<bool>,
}

/// Replaces one listed model's input-modality override; `null` = automatic.
async fn put_model_modalities(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Json(edit): Json<ModalityEdit>,
) -> Response {
    let value = Modalities {
        image: edit.image,
        pdf: edit.pdf,
        audio: edit.audio,
    };
    let models = match list_models(&state).await {
        Ok(models) => models,
        Err(e) => return db_error(e),
    };
    let Some(entry) = models.iter().find(|m| m.genai_name == edit.model) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "unknown_model",
            "not a listed model's genai_name",
        );
    };
    if let Some(modality) = Modality::ALL.into_iter().find(|m| {
        value.get(*m) == Some(true)
            && !crate::media_capabilities::wire_carries(&entry.genai_name, *m)
    }) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unsupported_modality",
            &format!(
                "this model's wire cannot carry {} natively",
                serde_json::to_value(modality)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default()
            ),
        );
    }
    let provider = entry.provider.clone();
    if let Err(e) = db::set_modality_override(&state.pool, &edit.model, value).await {
        return db_error(e);
    }
    events::emit(&state.events, SystemEvent::ModelsUpdated { provider });
    let models = match list_models(&state).await {
        Ok(models) => models,
        Err(e) => return db_error(e),
    };
    match models.into_iter().find(|m| m.genai_name == edit.model) {
        Some(entry) => Json(serde_json::json!({
            "model": entry.genai_name,
            "supports_images": entry.supports_images,
            "input_modalities": entry.input_modalities,
        }))
        .into_response(),
        None => error_response(StatusCode::NOT_FOUND, "unknown_model", "model was removed"),
    }
}

/// One row of a built-in provider's model checklist.
#[derive(serde::Serialize)]
struct CatalogEntry {
    id: String,
    label: String,
    /// Unchecked by the user: omitted from `GET /models`, still dispatchable.
    hidden: bool,
    /// In the provider's latest discovery result.
    listed: bool,
    /// First listed by the latest discovery run that changed the set.
    new: bool,
    /// Listed by an earlier discovery run but not the latest.
    retired: bool,
}

#[derive(serde::Serialize)]
struct Catalog {
    provider: String,
    discovery: bool,
    discovered_at: Option<i64>,
    models: Vec<CatalogEntry>,
}

#[allow(clippy::result_large_err)]
fn parse_provider(raw: &str) -> Result<ProviderName, Response> {
    ProviderName::parse(raw).ok_or_else(|| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_provider",
            &format!("'{raw}' is not a recognized provider"),
        )
    })
}

fn names_entry(ids: Option<&Vec<String>>, entry: &ModelEntry) -> bool {
    ids.is_some_and(|ids| {
        ids.iter()
            .any(|id| *id == entry.id || id_matches_model(id, &entry.genai_name))
    })
}

async fn build_catalog(state: &AppState, provider: ProviderName) -> Result<Catalog, sqlx::Error> {
    let claimed = claimed_names(state).await?;
    let meta = db::get_discovery_meta(&state.pool)
        .await?
        .remove(provider.as_str());
    let hidden: HashSet<String> = db::get_hidden_models(&state.pool)
        .await?
        .remove(provider.as_str())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let (entries, mine) = {
        let keys = state
            .provider_keys
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let discovered = state
            .discovered_models
            .read()
            .unwrap_or_else(|p| p.into_inner());
        let mine: DiscoveredModels = discovered
            .iter()
            .filter(|m| m.provider == provider)
            .cloned()
            .collect();
        (
            builtin_and_discovered_entries(
                &keys,
                &discovered,
                &claimed,
                &Default::default(),
                &MediaInputs::default(),
            ),
            mine,
        )
    };
    let models = entries
        .into_iter()
        .filter(|entry| entry.provider == provider.as_str())
        .map(|entry| {
            let listed = entry.source == "discovered"
                || find_discovered_for_model(&mine, &entry.genai_name).is_some();
            CatalogEntry {
                hidden: hidden.contains(&entry.id),
                new: names_entry(meta.as_ref().map(|m| &m.new_models), &entry),
                retired: !listed && names_entry(meta.as_ref().map(|m| &m.seen), &entry),
                listed,
                id: entry.id,
                label: entry.label,
            }
        })
        .collect();
    Ok(Catalog {
        provider: provider.as_str().to_string(),
        discovery: crate::model_discovery::supports_discovery(provider),
        discovered_at: meta.map(|m| m.discovered_at),
        models,
    })
}

async fn get_provider_catalog(
    State(state): State<AppState>,
    Path(provider): Path<String>,
) -> Response {
    let provider = match parse_provider(&provider) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match build_catalog(&state, provider).await {
        Ok(catalog) => Json(catalog).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogEdit {
    #[serde(default)]
    hide: Vec<String>,
    #[serde(default)]
    show: Vec<String>,
}

static HIDDEN_MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Upper bound on one hide/show edit, matching the custom-model batch cap.
const MAX_CATALOG_EDIT: usize = 5000;

async fn put_provider_catalog(
    State(state): State<AppState>,
    CurrentUser(_user): CurrentUser,
    Path(provider): Path<String>,
    Json(edit): Json<CatalogEdit>,
) -> Response {
    let provider = match parse_provider(&provider) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if edit.hide.len() + edit.show.len() > MAX_CATALOG_EDIT {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            &format!("at most {MAX_CATALOG_EDIT} models per edit"),
        );
    }
    let hide: HashSet<String> = edit.hide.into_iter().collect();
    let show: HashSet<String> = edit.show.into_iter().collect();
    if !hide.is_disjoint(&show) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "a model cannot be both hidden and shown",
        );
    }
    let _serialized = HIDDEN_MUTATION.lock().await;
    let catalog = match build_catalog(&state, provider).await {
        Ok(catalog) => catalog,
        Err(e) => return db_error(e),
    };
    let ids: HashSet<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
    if let Some(unknown) = hide.iter().find(|id| !ids.contains(id.as_str())) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unknown_model",
            &format!("'{unknown}' is not one of {}'s models", provider.as_str()),
        );
    }
    let mut hidden = match db::get_hidden_models(&state.pool).await {
        Ok(hidden) => hidden,
        Err(e) => return db_error(e),
    };
    let mine = hidden.entry(provider.as_str().to_string()).or_default();
    mine.retain(|id| !show.contains(id));
    let kept: HashSet<String> = mine.iter().cloned().collect();
    let mut added: Vec<String> = hide.into_iter().filter(|id| !kept.contains(id)).collect();
    added.sort();
    mine.extend(added);
    if mine.is_empty() {
        hidden.remove(provider.as_str());
    }
    if let Err(e) = db::set_hidden_models(&state.pool, &hidden).await {
        return db_error(e);
    }
    events::emit(
        &state.events,
        SystemEvent::ModelsUpdated {
            provider: provider.as_str().to_string(),
        },
    );
    match build_catalog(&state, provider).await {
        Ok(catalog) => Json(catalog).into_response(),
        Err(e) => db_error(e),
    }
}
