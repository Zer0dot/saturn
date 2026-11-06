use super::state::*;
use crate::helpers::provider_models::{prefill_tiers, supports_discovery};
use crate::models::{placeholder_defaults_for, TierName};
use saturn_app_client::surfaces::settings::providers::*;

pub fn project(state: &State) -> ModelsProvidersData {
    let mut data = ModelsProvidersData {
        loaded: state.snapshot.is_some(),
        error: state.error.clone(),
        query: state.query.clone(),
        chosen: state.chosen.clone(),
        ..Default::default()
    };
    let Some(snapshot) = &state.snapshot else {
        return data;
    };
    let query = state.query.trim().to_lowercase();
    let matches = |value: &str| query.is_empty() || value.to_lowercase().contains(&query);
    data.catalog = BUILTINS
        .iter()
        .filter(|(_, label)| matches(label))
        .map(|(id, label)| (id.to_string(), label.to_string()))
        .collect();
    data.builtins = BUILTINS
        .iter()
        .filter(|(id, label)| (snapshot.keys.get(id) || state.chosen == *id) && matches(label))
        .map(|(id, label)| ProviderRow {
            id: id.to_string(),
            label: label.to_string(),
            configured: snapshot.keys.get(id),
            key: state
                .keys
                .get(&format!("provider:{id}"))
                .cloned()
                .unwrap_or_default(),
            can_discover: supports_discovery(id),
            models: snapshot
                .models
                .iter()
                .filter(|model| model.provider == *id)
                .map(|model| format!("{} · {}", model.label, model.id))
                .collect(),
            model_count: snapshot
                .models
                .iter()
                .filter(|model| model.provider == *id)
                .count(),
            status: state.status(&format!("provider:{id}")),
        })
        .collect();
    data.custom = snapshot
        .custom
        .iter()
        .filter(|provider| {
            provider.managed_by.is_none()
                && (matches(&provider.display_name)
                    || provider.models.iter().any(|model| matches(&model.model_id)))
        })
        .map(|provider| {
            let draft = state
                .model_drafts
                .get(&provider.id)
                .cloned()
                .unwrap_or_default();
            CustomProviderRow {
                id: provider.id.clone(),
                label: provider.display_name.clone(),
                url: provider.base_url.clone(),
                protocol: provider.wire_protocol.clone(),
                configured: provider.has_key,
                key: state
                    .keys
                    .get(&format!("custom:{}", provider.id))
                    .cloned()
                    .unwrap_or_default(),
                model_id: draft.0,
                model_label: draft.1,
                models: provider
                    .models
                    .iter()
                    .map(|model| CustomModelRow {
                        id: model.id.clone(),
                        model: model.model_id.clone(),
                        label: model.display_label.clone(),
                        status: state.status(&format!("model:{}", model.id)),
                    })
                    .collect(),
                status: state.status(&format!("custom:{}", provider.id)),
                model_status: state.status(&format!("custom-model:{}", provider.id)),
            }
        })
        .collect();
    data.new_custom = state.custom.clone();
    if data.new_custom.protocol.is_empty() {
        data.new_custom.protocol = "openai".into();
    }
    data.new_custom.status = state.status("custom:new");
    data.new_custom.status.pending |= state.testing;
    for (id, selected) in &mut data.new_custom.discovered {
        *selected = state.selected.contains(id);
    }
    if let Some(codex) = &snapshot.codex {
        data.codex = CodexView {
            available: true,
            connected: codex.connected,
            pending_login: codex.pending_login,
            needs_relogin: codex.needs_relogin,
            plan: codex.plan.clone(),
            models: codex.models.len(),
            redirect: state.redirect.clone(),
            authorize_url: state.authorize_url.clone(),
            status: state.status("codex:login"),
        };
    }
    if let Some(claude) = &snapshot.claude {
        data.claude = ClaudeView {
            available: true,
            connected: claude.connected,
            pending_login: claude.pending_login,
            needs_relogin: claude.needs_relogin,
            plan: claude.plan.clone(),
            models: claude.models.len(),
            code: state.claude_code.clone(),
            authorize_url: state.claude_authorize_url.clone(),
            status: state.status("claude:login"),
        };
    }
    data.models = snapshot
        .models
        .iter()
        .map(|model| ModelChoice {
            id: model.id.clone(),
            label: model.picker_label(),
            available: model.dispatchable,
        })
        .collect();
    data.tiers = [
        ("cheap", &snapshot.tiers.cheap),
        ("normal", &snapshot.tiers.normal),
        ("powerful", &snapshot.tiers.powerful),
    ]
    .into_iter()
    .map(|(name, model)| TierRow {
        name: name.into(),
        model: model.clone(),
        status: state.status(&format!("tier:{name}")),
    })
    .collect();
    data.default_tier = snapshot.default_tier.as_str().into();
    data.default_effort = snapshot.effort.clone();
    data.default_status = state.status("models:default");
    data.effort_status = state.status("models:effort");
    data.prefill_status = state.status("tier:prefill");
    let prefill = prefill_tiers(&snapshot.keys);
    let values = [prefill.0, prefill.1, prefill.2];
    data.can_prefill = values.iter().flatten().next().is_some()
        && values.iter().flatten().all(|id| {
            snapshot
                .models
                .iter()
                .any(|model| model.id == *id && model.dispatchable)
        });
    let mut seen = std::collections::BTreeSet::new();
    data.contexts = snapshot
        .models
        .iter()
        .filter(|model| {
            model.dispatchable
                && (matches(&model.label) || matches(&model.id) || matches(&model.group))
        })
        .filter_map(|model| {
            let key = &model.genai_name;
            if !seen.insert(key.clone()) {
                return None;
            }
            let baseline = snapshot
                .context
                .overrides
                .get(key)
                .cloned()
                .unwrap_or_default();
            let draft = state
                .contexts
                .get(key)
                .cloned()
                .unwrap_or_else(|| ContextDraft::new(baseline.clone()));
            let defaults = placeholder_defaults_for(
                &snapshot.context.global,
                snapshot.context.discovered.get(key),
                baseline.max_tokens,
            );
            Some(ContextRow {
                key: key.clone(),
                label: model.label.clone(),
                max_tokens: draft.max,
                compact_threshold: draft.threshold,
                retain_percent: draft.retain,
                defaults: format!(
                    "Inherited window {}, compact {}, retained tail {} tokens",
                    defaults.max_tokens, defaults.compact_threshold, defaults.compact_tail_tokens
                ),
                has_override: snapshot.context.overrides.contains_key(key),
                status: state.status(&format!("context:{key}")),
            })
        })
        .collect();
    data
}
pub fn tier(value: &str) -> Option<TierName> {
    match value {
        "cheap" => Some(TierName::Cheap),
        "normal" => Some(TierName::Normal),
        "powerful" => Some(TierName::Powerful),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ModelEntry, TierModels};
    use dioxus::prelude::*;

    fn html(data: ModelsProvidersData) -> String {
        let mut dom = VirtualDom::new_with_props(
            |data: ModelsProvidersData| rsx! { ModelsProvidersView { data, on_intent: |_| {} } },
            data,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn cold_load_shows_loading_then_stored_tiers_not_defaults() {
        let cold = html(project(&State::default()));
        assert!(cold.contains("Loading providers and model settings"));
        assert!(!cold.contains("Model tiers"));
        let model = |id: &str| -> ModelEntry {
            serde_json::from_value(serde_json::json!({
                "id": id, "genai_name": id, "provider": "anthropic", "label": id, "dispatchable": true,
            }))
            .unwrap()
        };
        let loaded = State {
            snapshot: Some(Snapshot {
                models: vec![model("haiku"), model("sonnet"), model("opus")],
                tiers: TierModels {
                    cheap: "sonnet".into(),
                    normal: "opus".into(),
                    powerful: "opus".into(),
                },
                default_tier: TierName::Powerful,
                effort: "high".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let data = project(&loaded);
        let stored: Vec<_> = data.tiers.iter().map(|tier| tier.model.as_str()).collect();
        assert_eq!(stored, ["sonnet", "opus", "opus"]);
        let html = html(data);
        assert_eq!(html.matches("value=\"opus\" selected=true").count(), 2);
        assert_eq!(html.matches("value=\"sonnet\" selected=true").count(), 1);
        assert!(!html.contains("value=\"haiku\" selected=true"));
        assert!(html.contains("value=\"powerful\" selected=true"));
    }
}
