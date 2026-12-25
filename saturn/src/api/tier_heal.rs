//! Heal tiers whose model cannot dispatch: its key or its provider is gone.
//!
//! Broken tiers move to one provider: the first that already backs a working
//! tier, else the first with any candidate. Built-ins come first, then custom
//! models by creation, then the discovered models of providers without a
//! visible built-in. A tier takes the first model that suits it, else the first.

use super::models::provider_group_label;
use super::settings::{emit_legacy_effort_if_changed, reload_and_swap_tiers, tier_alias};
use super::{read, AppState};
use crate::config::{
    resolve_byok_auth, resolve_required_byok_provider, uses_openai_responses, ModelOverridesMap,
    ResolvedTiers, BUILTIN_MODELS,
};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::executor::{check_provider_key_required, routes_to_codex};
use crate::model_discovery::{
    find_discovered, id_matches_model, without_openai_wire, DiscoveredModel, DiscoveredModels,
};
use crate::provider_keys::ProviderName;
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use std::cmp::Reverse;
use std::collections::HashSet;

/// What one heal saw, for the next one to compare with.
#[derive(Default)]
pub struct LastHeal {
    listing: Option<DiscoveredModels>,
    /// Models that the Codex sign-in served.
    codex: HashSet<String>,
}

/// Re-point every tier stuck on a model that cannot dispatch. Errors are
/// logged: the triggering mutation already succeeded. Emits with
/// `set_by_user_id: "system"`; the client keys its heal notice on that.
pub async fn heal_broken_tiers(state: &AppState) {
    let mut last = state.last_heal.lock().await;
    let before = read(&state.tiers).clone();
    let listing = read(&state.discovered_models).clone();
    let previous = last.listing.as_ref().unwrap_or(&listing);
    match unset_dropped_tiers(state, previous, &listing).await {
        Ok(()) => last.listing = Some(listing),
        Err(e) => tracing::warn!(error = %e, "tier heal: failed to unset dropped models"),
    }
    // A mutation may have deleted a tier setting outright, so always reload.
    reload_tiers(state).await;
    if let Err(e) = repoint_broken_tiers(state).await {
        tracing::warn!(error = %e, "tier heal: failed; the next mutation retries");
    }
    reload_tiers(state).await;
    emit_changes(state, &before, &last.codex).await;
    let overrides = read(&state.models_overrides);
    let codex = overrides.keys().filter(|m| routes_to_codex(&overrides, m));
    last.codex = codex.cloned().collect();
}

/// Unsets tiers whose namespaced model left the listing. A reload rejects a
/// dropped bare id itself, but keeps any namespaced name.
async fn unset_dropped_tiers(
    state: &AppState,
    previous: &[DiscoveredModel],
    current: &[DiscoveredModel],
) -> Result<(), sqlx::Error> {
    let dropped = |model: &String| {
        let overrides = read(&state.models_overrides);
        find_discovered(previous, model).is_some()
            && !state.config.pin_routable(&overrides, current, model)
    };
    for (_, key, _) in db::TIER_KEYS {
        let model = db::get_setting(&state.pool, key).await?;
        if model.as_ref().is_some_and(dropped) {
            db::delete_setting(&state.pool, key).await?;
        }
    }
    Ok(())
}

async fn repoint_broken_tiers(state: &AppState) -> Result<(), sqlx::Error> {
    let mut candidates = candidates(state).await?;
    let keyed =
        db::keyed_custom_model_names(&state.pool, state.config.selfhost.codex_oauth).await?;
    // Never re-point away from a keyed model whose key may decrypt again;
    // anything that cannot come back on its own must heal.
    let withheld =
        |model: &String| keyed.contains(model) && !state.config.genai_name_is_reserved(model);

    let tiers = read(&state.tiers).clone();
    let current = [&tiers.cheap, &tiers.normal, &tiers.powerful];
    let mut broken = Vec::new();
    let mut in_use = HashSet::new();
    {
        let overrides = read(&state.models_overrides);
        let gate =
            |model: &str| check_provider_key_required(model, &state.provider_keys, &overrides);
        // Candidacy must pass the exact dispatch gate.
        candidates.retain(|c| gate(&state.config.resolve_model(&c.model)).is_none());
        for ((tier, key, _), model) in db::TIER_KEYS.into_iter().zip(current) {
            match gate(model) {
                None => in_use.extend(provider_of(model, &candidates, &overrides)),
                Some(_) if withheld(model) => {}
                Some(_) => broken.push((tier, key)),
            }
        }
    }

    // An expired sign-in keeps its token, but only the user can renew it.
    let sign_in = db::get_codex_auth(&state.pool).await?;
    if sign_in.is_some_and(|sign_in| sign_in.refresh_failed) {
        let overrides = read(&state.models_overrides);
        candidates.retain(|c| !routes_to_codex(&overrides, &c.model));
    }

    let home = candidates.iter().find(|c| in_use.contains(&c.provider));
    let Some(home) = home.or(candidates.first()).map(|c| c.provider.clone()) else {
        return Ok(());
    };
    candidates.retain(|c| c.provider == home);
    for (tier, key) in broken {
        if let Some(pick) = pick_for_tier(&candidates, tier) {
            db::set_setting(&state.pool, key, pick).await?;
            tracing::info!(tier, model = %pick, "tier heal: re-pointed tier at a dispatchable model");
        }
    }
    Ok(())
}

/// The `Candidate::provider` whose key the working `model` spends. The model
/// itself need not be a candidate.
fn provider_of(
    model: &str,
    candidates: &[Candidate],
    overrides: &ModelOverridesMap,
) -> Option<String> {
    if let Some(candidate) = candidates.iter().find(|c| c.model == model) {
        return Some(candidate.provider.clone());
    }
    byok_slot(model, overrides).map(|slot| slot.as_str().to_string())
}

fn byok_slot(model: &str, overrides: &ModelOverridesMap) -> Option<ProviderName> {
    let adapter = AdapterKind::from_model(model).ok()?;
    resolve_required_byok_provider(overrides, model, adapter)
}

/// Whether a turn on `model` sends a credential other than the Codex sign-in.
fn spends_a_key(state: &AppState, model: &str) -> bool {
    let overrides = read(&state.models_overrides);
    let auth = AdapterKind::from_model(model)
        .ok()
        .and_then(|adapter| resolve_byok_auth(&overrides, &state.provider_keys, model, adapter));
    !routes_to_codex(&overrides, model) && !matches!(auth, None | Some(AuthData::None))
}

/// The provider of `model` as `GET /models` groups it.
async fn provider_name(state: &AppState, model: &str) -> Option<String> {
    let codex = state.config.selfhost.codex_oauth;
    let custom = db::list_custom_models_for_discovery(&state.pool, codex).await;
    let mut custom = custom.unwrap_or_default().into_iter();
    let reserved = state.config.genai_name_is_reserved(model);
    if let Some(custom) = custom.find(|custom| !reserved && custom.genai_name == model) {
        return Some(custom.group);
    }
    let slot = byok_slot(model, &read(&state.models_overrides))?;
    Some(provider_group_label(slot).to_string())
}

/// Per-tier events for re-pointed tiers, plus the legacy effort event when the
/// heal (or the reload's effort normalization) moved the default-tier alias.
async fn emit_changes(state: &AppState, before: &ResolvedTiers, codex: &HashSet<String>) {
    emit_legacy_effort_if_changed(state, &before.reasoning_effort, "system");
    let after = read(&state.tiers).clone();
    for (tier, _, _) in db::TIER_KEYS {
        let (old, new) = (tier_alias(before, tier), tier_alias(&after, tier));
        if new == old {
            continue;
        }
        let model = state.config.resolve_model(new);
        let provider_name = provider_name(state, &model).await;
        let from_sign_in =
            codex.contains(&state.config.resolve_model(old)) && spends_a_key(state, &model);
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: tier.to_string(),
                model: Some(new.to_string()),
                effort: after.efforts.get(tier).cloned().flatten(),
                provider_name,
                from_sign_in,
                set_by_user_id: "system".to_string(),
            },
        );
    }
}

async fn reload_tiers(state: &AppState) {
    if let Err(e) = reload_and_swap_tiers(state).await {
        tracing::warn!(error = %e, "tier heal: failed to reload tiers");
    }
}

/// A model a tier could move to.
struct Candidate {
    /// BYOK slot or custom-provider id.
    provider: String,
    /// Tier value: a built-in id or a genai name.
    model: String,
    /// The tier it suits.
    hint: Option<String>,
}

/// What `GET /models` offers from keyed providers, in preference order. Not
/// authoritative alone.
async fn candidates(state: &AppState) -> Result<Vec<Candidate>, sqlx::Error> {
    let hidden = db::get_hidden_models(&state.pool).await?;
    let custom =
        db::list_custom_models_for_discovery(&state.pool, state.config.selfhost.codex_oauth)
            .await?;
    let mut discovered = read(&state.discovered_models).clone();

    let overrides = read(&state.models_overrides);
    let keys = read(&state.provider_keys);
    let offered = |provider: ProviderName, id: &str| {
        let same = |stored: &String| without_openai_wire(stored) == without_openai_wire(id);
        let hidden = hidden.get(provider.as_str());
        keys.get(provider).is_some() && !hidden.is_some_and(|ids| ids.iter().any(same))
    };
    let mut out = Vec::new();
    for m in BUILTIN_MODELS.iter().filter(|m| offered(m.provider, m.id)) {
        out.push(Candidate {
            provider: m.provider.as_str().to_string(),
            model: m.id.to_string(),
            hint: m.tier_hint.map(String::from),
        });
    }
    for m in custom {
        // A reserved name would spend the built-in's key, not this provider's.
        if m.has_key && !state.config.genai_name_is_reserved(&m.genai_name) {
            out.push(Candidate {
                provider: m.provider_id,
                model: m.genai_name,
                hint: m.tier_hint,
            });
        }
    }
    // A Responses id stored with a namespace would run on Chat, without tools:
    // that listing awaits its refresh.
    let outdated = |d: &DiscoveredModel| {
        let bare = without_openai_wire(&d.id);
        bare != d.id && uses_openai_responses(bare)
    };
    if discovered.iter().any(outdated) {
        discovered.retain(|d| d.provider != ProviderName::OpenAI);
    }
    discovered.retain(|d| {
        offered(d.provider, &d.id)
            // An overridden name spends its operator's or custom provider's key.
            && !overrides.contains_key(&d.id)
            && !out.iter().any(|c| c.provider == d.provider.as_str())
            && !BUILTIN_MODELS
                .iter()
                .any(|m| id_matches_model(&d.id, m.genai_name))
    });
    out.extend(judge_by_name(discovered));
    Ok(out)
}

/// Candidates for models known only by name. The best general default leads:
/// `normal` before `powerful` before `cheap`, then the newest version, then the
/// shortest id (undated, no variant).
fn judge_by_name(models: Vec<DiscoveredModel>) -> Vec<Candidate> {
    /// Specialised lines and Gemma, whose versions do not compare to Gemini's.
    const NEVER: &[&str] = &["codex", "cyber", "ft", "gemma", "pro"];
    const POWERFUL: &[&str] = &["astra", "opus"];
    const CHEAP: &[&str] = &["haiku", "lite", "luna", "mini", "nano"];

    let mut ranked = Vec::new();
    for m in models {
        let parts: Vec<&str> = m.id.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        let has = |words: &[&str]| parts.iter().any(|part| words.contains(part));
        if has(NEVER) {
            continue;
        }
        let (rank, hint) = if has(CHEAP) {
            (2, "cheap")
        } else if has(POWERFUL) {
            (1, "powerful")
        } else {
            (0, "normal")
        };
        // The first run of numbers: `gpt-4o` is 4, `o3` is 3. A date ends it.
        let version: Vec<u32> = parts
            .iter()
            .map(|part| part.trim_matches(['o', 'v']).parse().ok())
            .skip_while(Option::is_none)
            .map_while(|number| number.filter(|n| *n < 100))
            .collect();
        let key = (rank, Reverse(version), m.id.len(), m.id.clone());
        let candidate = Candidate {
            provider: m.provider.as_str().to_string(),
            model: m.id,
            hint: Some(hint.to_string()),
        };
        ranked.push((key, candidate));
    }
    ranked.sort_by(|(a, _), (b, _)| a.cmp(b));
    ranked.into_iter().map(|(_, c)| c).collect()
}

/// First candidate whose hint matches `tier`, else the first candidate.
fn pick_for_tier<'a>(candidates: &'a [Candidate], tier: &str) -> Option<&'a str> {
    candidates
        .iter()
        .find(|c| c.hint.as_deref() == Some(tier))
        .or(candidates.first())
        .map(|c| c.model.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_prefers_the_first_hint_match_else_the_first_candidate() {
        let cand = |v: &str, h: Option<&str>| Candidate {
            provider: "p".into(),
            model: v.into(),
            hint: h.map(String::from),
        };
        let anthropic = [
            cand("claude-haiku-4-5", Some("cheap")),
            cand("claude-sonnet-4-6", Some("normal")),
            cand("claude-opus-4-8", Some("powerful")),
            cand("claude-opus-4-7", Some("powerful")),
        ];
        let moonshot = [
            cand("kimi-k2.6", Some("normal")),
            cand("kimi-k3", Some("powerful")),
        ];
        let hintless = [cand("openai::glm-5.1", None)];
        for (candidates, tier, expected) in [
            (&anthropic[..], "cheap", Some("claude-haiku-4-5")),
            (&anthropic[..], "normal", Some("claude-sonnet-4-6")),
            (&anthropic[..], "powerful", Some("claude-opus-4-8")),
            (&moonshot[..], "cheap", Some("kimi-k2.6")),
            (&moonshot[..], "powerful", Some("kimi-k3")),
            (&hintless[..], "normal", Some("openai::glm-5.1")),
            (&[][..], "cheap", None),
        ] {
            assert_eq!(pick_for_tier(candidates, tier), expected, "{tier}");
        }
    }

    /// Each word's id has the highest version, so it leads if the word is lost.
    #[test]
    fn names_rank_general_models_first_and_drop_specialised_ones() {
        for (hint, listed, expected) in [
            (
                "normal",
                &[
                    "gpt-9-codex",
                    "gpt-9-cyber",
                    "gpt-9-pro",
                    "ft:gpt-9:acme::id",
                    "gemini::gemma-9-31b-it",
                    "gpt-5",
                ][..],
                &["gpt-5"][..],
            ),
            (
                "cheap",
                &[
                    "gemini::gemini-9-flash-lite",
                    "claude-haiku-9",
                    "gpt-9-nano",
                    "gpt-9-mini",
                    "gpt-9-luna",
                ],
                &[
                    "gpt-9-luna",
                    "gpt-9-mini",
                    "gpt-9-nano",
                    "claude-haiku-9",
                    "gemini::gemini-9-flash-lite",
                ],
            ),
            (
                "powerful",
                &["claude-opus-9", "gpt-9-astra"],
                &["gpt-9-astra", "claude-opus-9"],
            ),
            (
                "normal",
                &[
                    "chat-latest",
                    "gemini::gemini-2.0-flash-001",
                    "gemini::gemini-2.5-flash-preview-09-2025",
                    "gemini::gemini-2.5-flash-preview-05-20",
                    "openai::o3",
                    "gpt-5.5-2026-04-23",
                    "gemini::gemini-2.5-flash",
                    "openai::gpt-4o",
                    "deepseek::deepseek-v4.1-flash",
                    "gpt-5.5",
                ],
                &[
                    "gpt-5.5",
                    "gpt-5.5-2026-04-23",
                    "deepseek::deepseek-v4.1-flash",
                    "openai::gpt-4o",
                    "openai::o3",
                    "gemini::gemini-2.5-flash",
                    "gemini::gemini-2.5-flash-preview-05-20",
                    "gemini::gemini-2.5-flash-preview-09-2025",
                    "gemini::gemini-2.0-flash-001",
                    "chat-latest",
                ],
            ),
        ] {
            let model = |id: &&str| DiscoveredModel {
                id: id.to_string(),
                display_name: String::new(),
                provider: ProviderName::OpenAI,
                max_input_tokens: None,
                max_output_tokens: None,
                supports_thinking: None,
            };
            let judged = judge_by_name(listed.iter().map(model).collect());
            let ids: Vec<&str> = judged.iter().map(|c| c.model.as_str()).collect();
            assert_eq!(ids, expected);
            let hinted = |c: &Candidate| c.hint.as_deref() == Some(hint);
            assert!(judged.iter().all(hinted), "{hint}: {ids:?}");
        }
    }

    #[tokio::test]
    async fn an_overlapped_heal_never_picks_a_provider_removed_meanwhile() {
        let state = crate::api::demos::app_state().await;
        let before = read(&state.tiers).normal_alias.clone();
        let keys = &state.provider_keys;
        let key = "sk-test".to_string();
        keys.write().unwrap().set(ProviderName::Gemini, key);
        let running = state.last_heal.lock().await;
        let mut heal = Box::pin(heal_broken_tiers(&state));
        let wait = std::time::Duration::from_millis(200);
        let early = tokio::time::timeout(wait, &mut heal).await;
        assert!(early.is_err(), "a heal waits for the running one");
        keys.write().unwrap().remove(ProviderName::Gemini);
        drop(running);
        heal.await;
        assert_eq!(read(&state.tiers).normal_alias, before);
    }
}
