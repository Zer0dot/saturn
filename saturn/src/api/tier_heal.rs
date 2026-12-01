//! Tier self-heal: after any provider-key or custom-provider mutation (and
//! once at startup), re-points tiers whose model can no longer dispatch at a
//! dispatchable one, so tier defaults never resolve to a keyless model.

use super::AppState;
use crate::config::BUILTIN_MODELS;
use crate::db;
use crate::events::{self, SystemEvent};
use crate::executor::check_provider_key_required;

const TIERS: [(&str, &str); 3] = [
    ("cheap", db::TIER_KEY_CHEAP),
    ("normal", db::TIER_KEY_NORMAL),
    ("powerful", db::TIER_KEY_POWERFUL),
];

/// Re-point every tier stuck on an un-dispatchable model. No-op when all
/// tiers dispatch or no dispatchable candidate exists; errors are logged,
/// never propagated — the triggering mutation already succeeded. Settings
/// writes are last-write-wins with concurrent explicit tier POSTs (same
/// semantics as the settings endpoints themselves). Emits with
/// `set_by_user_id: "system"` — a heal is a system action even when a user's
/// mutation triggered it, and the client keys its notice toast on that.
pub async fn heal_broken_tiers(state: &AppState) {
    let before = tier_aliases(state);
    let before_effort = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .reasoning_effort
        .clone();
    // Reload no matter what heal decides: a mutation may have deleted a tier
    // setting outright (its model's provider was removed), which leaves the
    // live snapshot pointing at a model the DB no longer names.
    reload_tiers(state).await;
    let raw = match candidate_rows(state).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "tier heal: failed to list candidate models");
            emit_alias_changes(state, &before, &before_effort);
            return;
        }
    };

    // Veto re-pointing away from a model that is absent from the map for a
    // reason that will pass: an undecryptable key. Everything that cannot come
    // back on its own must still heal, or its tier strands every default-tier
    // agent with no recovery — a keyless row, a reserved name the built-in
    // permanently outranks, and a managed model whose sign-in is off.
    let withheld: std::collections::HashSet<String> =
        match db::keyed_custom_model_names(&state.pool, state.config.selfhost.managed_providers())
            .await
        {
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

    // Tiers snapshotted after the DB fetch so the broken judgment and the
    // candidate filter run against one consistent lock acquisition.
    let (aliases, broken, candidates) = {
        let overrides = state
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (aliases, resolved) = {
            let t = state.tiers.read().expect("tiers RwLock poisoned");
            (
                [
                    t.cheap_alias.clone(),
                    t.normal_alias.clone(),
                    t.powerful_alias.clone(),
                ],
                [t.cheap.clone(), t.normal.clone(), t.powerful.clone()],
            )
        };
        let broken: Vec<usize> = (0..3)
            .filter(|&i| {
                check_provider_key_required(&resolved[i], &state.provider_keys, &overrides)
                    .is_some()
                    && !withheld.contains(&resolved[i])
            })
            .collect();
        // Candidacy must pass the exact dispatch gate — a keyed custom row can
        // still be un-dispatchable (built-in genai_name collision, bad decrypt).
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
        let (tier, key) = TIERS[i];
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

fn tier_aliases(state: &AppState) -> [String; 3] {
    let tiers = state.tiers.read().expect("tiers RwLock poisoned");
    [
        tiers.cheap_alias.clone(),
        tiers.normal_alias.clone(),
        tiers.powerful_alias.clone(),
    ]
}

/// Per-tier events for re-pointed tiers, plus the legacy effort event when the
/// heal (or the reload's effort normalization) moved the default-tier alias.
fn emit_alias_changes(state: &AppState, before: &[String; 3], before_effort: &str) {
    super::settings::emit_legacy_effort_if_changed(state, before_effort, "system");
    let efforts = state
        .tiers
        .read()
        .expect("tiers RwLock poisoned")
        .efforts
        .clone();
    for (i, model) in tier_aliases(state).into_iter().enumerate() {
        if model == before[i] {
            continue;
        }
        events::emit(
            &state.events,
            SystemEvent::SettingsTierModelsUpdated {
                tier: TIERS[i].0.to_string(),
                model: Some(model),
                effort: efforts.get(TIERS[i].0).cloned().flatten(),
                set_by_user_id: "system".to_string(),
            },
        );
    }
}

/// Re-read the tier settings into the shared snapshot dispatch resolves
/// against. A DB write alone does not reach it.
async fn reload_tiers(state: &AppState) {
    // Snapshot: get_tier_settings awaits, so the guard can't be held across it.
    let discovered = state
        .discovered_models
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let custom = state
        .models_overrides
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    match db::get_tier_settings(&state.pool, &state.config, &discovered, &custom).await {
        Ok(new_tiers) => *state.tiers.write().expect("tiers RwLock poisoned") = new_tiers,
        Err(e) => tracing::warn!(error = %e, "tier heal: failed to reload tiers"),
    }
}

/// `(tier value, tier_hint)` pre-candidates: unhidden built-in models whose BYOK slot
/// is set (registry order = preference order), then keyed custom models. The
/// caller re-checks each against the dispatch gate — this list alone is not
/// authoritative.
async fn candidate_rows(state: &AppState) -> Result<Vec<(String, Option<String>)>, sqlx::Error> {
    let mut out = Vec::new();
    let hidden = db::get_hidden_models(&state.pool).await?;
    {
        let keys = state
            .provider_keys
            .read()
            .unwrap_or_else(|e| e.into_inner());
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
        db::list_custom_models_for_discovery(&state.pool, state.config.selfhost.managed_providers())
            .await?
    {
        // A reserved name loses the override slot to the built-in, so healing
        // onto it would spend that entry's key, not this provider's.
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
    use super::*;

    fn cand(value: &str, hint: Option<&str>) -> (String, Option<String>) {
        (value.to_string(), hint.map(String::from))
    }

    #[test]
    fn pick_prefers_matching_hint() {
        let c = [
            cand("claude-haiku-4-5", Some("cheap")),
            cand("claude-sonnet-4-6", Some("normal")),
            cand("claude-opus-4-8", Some("powerful")),
            cand("claude-opus-4-7", Some("powerful")),
        ];
        assert_eq!(pick_for_tier(&c, "cheap"), Some("claude-haiku-4-5"));
        assert_eq!(pick_for_tier(&c, "normal"), Some("claude-sonnet-4-6"));
        // First hint match wins — registry order prefers the newer opus.
        assert_eq!(pick_for_tier(&c, "powerful"), Some("claude-opus-4-8"));
    }

    #[test]
    fn pick_falls_back_to_first_candidate() {
        // Moonshot-only: k2.6 hints normal, k3 powerful; cheap lands on first.
        let c = [
            cand("kimi-k2.6", Some("normal")),
            cand("kimi-k3", Some("powerful")),
        ];
        assert_eq!(pick_for_tier(&c, "cheap"), Some("kimi-k2.6"));
        assert_eq!(pick_for_tier(&c, "powerful"), Some("kimi-k3"));
        // Hint-less custom model covers every tier.
        let c = [cand("openai::glm-5.1", None)];
        assert_eq!(pick_for_tier(&c, "normal"), Some("openai::glm-5.1"));
    }

    #[test]
    fn pick_none_when_no_candidates() {
        assert_eq!(pick_for_tier(&[], "cheap"), None);
    }
}
