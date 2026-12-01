use super::state::*;
use crate::helpers::provider_models::{
    key_only, label_for, prefill_tiers, supports_discovery, PROVIDERS,
};
use crate::models::{placeholder_defaults_for, ModelEntry, TierName};
use saturn_app_client::surfaces::settings::providers::ladder::cost_rank;
use saturn_app_client::surfaces::settings::providers::*;

fn ladder_model(entry: &ModelEntry) -> LadderModel {
    LadderModel {
        id: entry.id.clone(),
        label: entry.picker_label(),
        group: if entry.group.is_empty() {
            label_for(&entry.provider).into()
        } else {
            entry.group.clone()
        },
        cost: cost_rank(&entry.id).or_else(|| cost_rank(&entry.genai_name)),
        efforts: entry.effort_levels(),
        available: entry.dispatchable,
    }
}

pub fn ladder(state: &State, snapshot: &Snapshot) -> LadderData {
    let base = snapshot.ladder();
    let draft = state.ladder.clone().unwrap_or_else(|| base.clone());
    let default_moved = draft.default_tier != base.default_tier;
    let rows: Vec<LadderRow> = TIER_ORDER
        .iter()
        .enumerate()
        .map(|(index, tier)| {
            let id = &draft.models[index];
            let model = snapshot
                .models
                .iter()
                .find(|entry| entry.id == *id)
                .map(|entry| {
                    let mut model = ladder_model(entry);
                    if !model.available {
                        model.label.push_str(" (unavailable)");
                    }
                    model
                })
                .unwrap_or_else(|| LadderModel {
                    id: id.clone(),
                    label: format!("{id} (unavailable)"),
                    efforts: snapshot.levels(id),
                    ..Default::default()
                });
            LadderRow {
                tier: tier.as_str().into(),
                model,
                effort: draft.efforts[index].clone(),
                model_changed: draft.models[index] != base.models[index],
                effort_changed: draft.efforts[index] != base.efforts[index],
                default_changed: default_moved
                    && (*tier == draft.default_tier || *tier == base.default_tier),
            }
        })
        .collect();
    let changes = rows
        .iter()
        .map(|row| row.model_changed as usize + row.effort_changed as usize)
        .sum::<usize>()
        + default_moved as usize;
    let prefill = prefill_tiers(&snapshot.keys);
    let values = [prefill.0, prefill.1, prefill.2];
    LadderData {
        rows,
        default_tier: draft.default_tier.as_str().into(),
        default_dirty: default_moved,
        models: snapshot.models.iter().map(ladder_model).collect(),
        changes,
        status: state.status("tier:ladder"),
        can_prefill: values.iter().flatten().next().is_some()
            && values.iter().flatten().all(|id| {
                snapshot
                    .models
                    .iter()
                    .any(|model| model.id == *id && model.dispatchable)
            }),
    }
}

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
    data.catalog = PROVIDERS
        .iter()
        .filter(|p| matches(p.label))
        .map(|p| (p.id.to_string(), p.label.to_string()))
        .collect();
    data.builtins = PROVIDERS
        .iter()
        .map(|p| (p.id, p.label))
        .filter(|(id, label)| (snapshot.keys.get(id) || state.chosen == *id) && matches(label))
        .map(|(id, label)| ProviderRow {
            key_only: key_only(id),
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
    data.ladder = ladder(state, snapshot);
    data.selected = state.row.clone();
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
    use crate::models::{ModelEntry, TierEfforts, TierModels};
    use dioxus::prelude::*;

    fn html(data: ModelsProvidersData) -> String {
        let mut dom = VirtualDom::new_with_props(
            |data: ModelsProvidersData| rsx! { ModelsProvidersView { data, on_intent: |_| {} } },
            data,
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    fn model(id: &str, efforts: Option<&[&str]>) -> ModelEntry {
        let mut value = serde_json::json!({
            "id": id, "genai_name": id, "provider": "anthropic", "label": id, "dispatchable": true,
        });
        if let Some(efforts) = efforts {
            value["reasoning_efforts"] = serde_json::json!(efforts);
        }
        serde_json::from_value(value).unwrap()
    }
    const FULL: &[&str] = &["off", "low", "medium", "high", "max"];

    fn loaded(efforts: Option<TierEfforts>) -> State {
        State {
            snapshot: Some(Snapshot {
                models: vec![
                    model("haiku", Some(&[])),
                    model("sonnet", Some(FULL)),
                    model("opus", Some(FULL)),
                    model("gpt", Some(&["low", "medium", "high", "xhigh"])),
                ],
                tiers: TierModels {
                    cheap: "haiku".into(),
                    normal: "sonnet".into(),
                    powerful: "opus".into(),
                    efforts,
                },
                default_tier: TierName::Powerful,
                effort: "max".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn cold_load_shows_loading_then_stored_ladder_not_defaults() {
        let cold = html(project(&State::default()));
        assert!(cold.contains("Loading providers and model settings"));
        assert!(!cold.contains("Model tiers"));
        let data = project(&loaded(Some(TierEfforts {
            cheap: None,
            normal: Some("high".into()),
            powerful: Some("low".into()),
        })));
        let stored: Vec<_> = data
            .ladder
            .rows
            .iter()
            .map(|row| (row.model.id.as_str(), row.effort.as_deref()))
            .collect();
        assert_eq!(
            stored,
            [
                ("haiku", None),
                ("sonnet", Some("high")),
                ("opus", Some("low"))
            ]
        );
        assert_eq!(data.ladder.default_tier, "powerful");
        assert_eq!(data.ladder.changes, 0);
        let html = html(data);
        assert!(html.contains("value=\"high\" checked=true"));
        assert!(html.contains("value=\"low\" checked=true"));
        assert!(html.contains("value=\"powerful\" checked=true"));
    }

    #[test]
    fn older_server_without_tier_efforts_uses_shared_effort_or_middle() {
        let state = loaded(None);
        let base = state.snapshot.as_ref().unwrap().ladder();
        assert_eq!(base.efforts, [None, Some("max".into()), Some("max".into())]);
    }

    #[test]
    fn model_switch_keeps_identical_levels_else_middle_and_body_is_atomic_delta() {
        let mut state = loaded(Some(TierEfforts {
            cheap: None,
            normal: Some("max".into()),
            powerful: Some("max".into()),
        }));
        // identical level set → keep max
        assert!(state.set_tier_model(TierName::Normal, "opus"));
        assert_eq!(
            state.ladder.as_ref().unwrap().efforts[1].as_deref(),
            Some("max")
        );
        // different set → middle
        state.set_tier_model(TierName::Powerful, "gpt");
        assert_eq!(
            state.ladder.as_ref().unwrap().efforts[2].as_deref(),
            Some("medium")
        );
        // non-adjustable → none
        state.set_tier_model(TierName::Normal, "haiku");
        assert_eq!(state.ladder.as_ref().unwrap().efforts[1], None);
        state.set_tier_model(TierName::Normal, "sonnet");
        state.edit_ladder(|draft, _| draft.default_tier = TierName::Cheap);
        let data = project(&state);
        assert_eq!(data.ladder.changes, 4);
        let fresh = state.snapshot.clone().unwrap();
        let body =
            super::super::actions::ladder_body(state.ladder.as_ref().unwrap(), &fresh).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"powerful": "gpt", "efforts": {"normal": "medium", "powerful": "medium"}, "default_tier": "cheap"})
        );
        // reverting every edit drops the draft
        state.set_tier_model(TierName::Powerful, "opus");
        state.edit_ladder(|draft, _| {
            draft.efforts = [None, Some("max".into()), Some("max".into())];
            draft.default_tier = TierName::Powerful;
        });
        assert!(state.ladder.is_none());
        assert_eq!(project(&state).ladder.changes, 0);
    }

    #[test]
    fn catalog_lists_every_builtin_and_jev_is_a_key_only_row() {
        let mut state = loaded(None);
        let catalog: Vec<_> = project(&state).catalog.into_iter().map(|c| c.0).collect();
        let builtins: Vec<_> = PROVIDERS.iter().map(|p| p.id.to_string()).collect();
        assert_eq!(catalog, builtins);
        assert!(catalog.contains(&"jev".to_string()));
        state.snapshot.as_mut().unwrap().keys.jev = true;
        state.row = "jev".into();
        let data = project(&state);
        let jev = data.builtins.iter().find(|row| row.id == "jev").unwrap();
        assert!(jev.key_only && jev.configured && !jev.can_discover);
        assert!(jev.models.is_empty());
        assert!(data
            .ladder
            .models
            .iter()
            .all(|m| m.group != "Jev (TypeSafe)"));
        let html = html(data);
        assert!(html.contains("Key set · tool approval scoring"));
        assert!(html.contains("serves no models"));
        assert!(!html.contains("View catalog models"));
    }

    #[test]
    fn unavailable_model_cannot_be_applied() {
        let mut state = loaded(None);
        state.set_tier_model(TierName::Cheap, "retired");
        let fresh = state.snapshot.clone().unwrap();
        assert!(
            super::super::actions::ladder_body(state.ladder.as_ref().unwrap(), &fresh).is_err()
        );
    }
}
