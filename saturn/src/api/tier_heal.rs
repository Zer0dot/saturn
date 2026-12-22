//! Heal tiers missing a key, but never bill a replacement for a retired pin.

use super::settings::{reload_and_swap_tiers, tier_alias};
use super::{read, AppState};
use crate::config::BUILTIN_MODELS;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::executor::check_provider_key_required;

/// Re-point every tier stuck on a model missing a key. Errors are logged:
/// the triggering mutation already succeeded. Last-write-wins against
/// concurrent explicit tier POSTs. Emits with `set_by_user_id: "system"`;
/// the client keys its heal notice on that.
pub async fn heal_broken_tiers(state: &AppState) {
    let before = aliases_of(&read(&state.tiers));
    let before_effort = read(&state.tiers).reasoning_effort.clone();
    // A mutation may have deleted a tier setting outright, so always reload.
    reload_tiers(state).await;
    let raw = match candidate_rows(state).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "tier heal: failed to list candidate models");
            emit_alias_changes(state, &before, &before_effort);
            return;
        }
    };

    // Never re-point away from a keyed model whose key may decrypt again;
    // anything that cannot come back on its own must heal.
    let withheld: std::collections::HashSet<String> =
        match db::keyed_custom_model_names(&state.pool, state.config.selfhost.codex_oauth).await {
            Ok(names) => names
                .into_iter()
                .filter(|n| !state.config.genai_name_is_reserved(n))
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "tier heal: failed to list keyed models");
                emit_alias_changes(state, &before, &before_effort);
                return;
            }
        };

    // Snapshot after the DB fetches so broken/candidates share one lock read.
    let (aliases, broken, candidates) = {
        let overrides = read(&state.models_overrides);
        let (aliases, resolved) = {
            let t = read(&state.tiers);
            (
                aliases_of(&t),
                [t.cheap.clone(), t.normal.clone(), t.powerful.clone()],
            )
        };
        let broken: Vec<usize> = (0..3)
            .filter(|&i| {
                matches!(
                    check_provider_key_required(&resolved[i], &state.provider_keys, &overrides),
                    Some(crate::executor::ExecutorError::MissingProviderKey { .. })
                ) && !withheld.contains(&resolved[i])
            })
            .collect();
        // Candidacy must pass the exact dispatch gate.
        let candidates: Vec<(String, Option<String>)> = raw
            .into_iter()
            .filter(|(value, _)| {
                let resolved = state.config.resolve_model(value);
                check_provider_key_required(&resolved, &state.provider_keys, &overrides).is_none()
            })
            .collect();
        (aliases, broken, candidates)
    };
    if broken.is_empty() || candidates.is_empty() {
        emit_alias_changes(state, &before, &before_effort);
        return;
    }

    let mut persisted = false;
    for i in broken {
        let (tier, key, _) = db::TIER_KEYS[i];
        let Some(pick) = pick_for_tier(&candidates, tier) else {
            continue;
        };
        if pick == aliases[i] {
            continue;
        }
        if let Err(e) = db::set_setting(&state.pool, key, pick).await {
            // Reload+emit what did persist; the rest heals on the next mutation.
            tracing::warn!(tier, error = %e, "tier heal: failed to persist tier model");
            break;
        }
        persisted = true;
        tracing::info!(tier, model = %pick, "tier heal: re-pointed tier at a dispatchable model");
    }
    if persisted {
        reload_tiers(state).await;
    }
    emit_alias_changes(state, &before, &before_effort);
}

fn aliases_of(tiers: &crate::config::ResolvedTiers) -> [String; 3] {
    db::TIER_KEYS.map(|(tier, _, _)| tier_alias(tiers, tier).to_string())
}

/// Per-tier events for re-pointed tiers, plus the legacy effort event when the
/// heal (or the reload's effort normalization) moved the default-tier alias.
fn emit_alias_changes(state: &AppState, before: &[String; 3], before_effort: &str) {
    super::settings::emit_legacy_effort_if_changed(state, before_effort, "system");
    let (after, efforts) = {
        let tiers = read(&state.tiers);
        (aliases_of(&tiers), tiers.efforts.clone())
    };
    for (i, model) in after.into_iter().enumerate() {
        if model == before[i] {
            continue;
        }
        let tier = db::TIER_KEYS[i].0;
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: tier.to_string(),
                model: Some(model),
                effort: efforts.get(tier).cloned().flatten(),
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

/// `(tier value, tier_hint)` pre-candidates in preference order: unhidden
/// keyed built-ins, then keyed custom models. Not authoritative alone.
async fn candidate_rows(state: &AppState) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    let mut out = Vec::new();
    let hidden = db::get_hidden_models(&state.pool).await?;
    {
        let keys = read(&state.provider_keys);
        for m in BUILTIN_MODELS.iter() {
            let is_hidden = hidden
                .get(m.provider.as_str())
                .is_some_and(|ids| ids.iter().any(|id| id == m.id));
            if keys.get(m.provider).is_some() && !is_hidden {
                out.push((m.id.to_string(), m.tier_hint.map(String::from)));
            }
        }
    }
    for m in
        db::list_custom_models_for_discovery(&state.pool, state.config.selfhost.codex_oauth).await?
    {
        // A reserved name would spend the built-in's key, not this provider's.
        if m.has_key && !state.config.genai_name_is_reserved(&m.genai_name) {
            out.push((m.genai_name, m.tier_hint));
        }
    }
    Ok(out)
}

/// First candidate whose hint matches `tier`, else the first candidate.
fn pick_for_tier<'a>(candidates: &'a [(String, Option<String>)], tier: &str) -> Option<&'a str> {
    candidates
        .iter()
        .find(|(_, hint)| hint.as_deref() == Some(tier))
        .or_else(|| candidates.first())
        .map(|(value, _)| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::pick_for_tier;

    #[test]
    fn pick_prefers_the_first_hint_match_else_the_first_candidate() {
        let cand = |v: &str, h: Option<&str>| (v.to_string(), h.map(String::from));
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
}
