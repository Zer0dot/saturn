use super::state::*;
use crate::helpers::provider_models::{
    is_builtin, key_only, label_for, prefill_tiers, supports_discovery, PROVIDERS,
};
use crate::models::{placeholder_defaults_for, DiscoveredContextDefaults, ModelEntry, TierName};
use saturn_app_client::surfaces::settings::providers::checklist::{
    project_checklist, ChecklistContext,
};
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

fn now_secs() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() / 1000.0) as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default()
    }
}

/// The checklist panel for a provider list row, when it has one.
pub fn checklist_view(state: &State, snapshot: &Snapshot, row: &str) -> Option<ChecklistView> {
    let source = snapshot.checklist(row)?;
    let save = state.guards.targets.get(&format!("models:{row}"));
    let discover = state.guards.targets.get(&format!("discover:{row}"));
    let draft = state.checklists.get(row).cloned().unwrap_or_default();
    let ui = state.checklist_ui.get(row).cloned().unwrap_or_default();
    let mut view = project_checklist(
        &source.items,
        &draft,
        &ui,
        ChecklistContext {
            row: row.into(),
            can_discover: source.can_discover,
            can_add: source.can_add,
            discovered_at: source.discovered_at,
            now: now_secs(),
            rediscovering: discover.is_some_and(|t| t.pending),
            status: state.status(&format!("models:{row}")),
            discover_error: discover.and_then(|t| t.error.clone()),
        },
    );
    view.saving = save.is_some_and(|t| t.pending);
    let prefix = inputs_target(row, "");
    for model in view.enabled.iter_mut() {
        let Some(inputs) = model.inputs.as_ref() else {
            continue;
        };
        model.inputs_busy = state
            .guards
            .targets
            .get(&inputs_target(row, &inputs.model))
            .is_some_and(|t| t.pending);
    }
    view.inputs_error = state
        .guards
        .targets
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .find_map(|(_, t)| t.error.clone());
    Some(view)
}

/// The provider list row whose Models box edits one registry entry.
struct RowOwner {
    id: String,
    label: String,
    /// The row is an editable provider surface; otherwise it is listed
    /// read-only so the model's overrides stay reachable.
    listed: bool,
}

fn models_only(slot: &str, label: String) -> RowOwner {
    RowOwner {
        id: format!("models-only:{slot}"),
        label,
        listed: false,
    }
}

/// Maps an entry to its row by the stable custom-provider id when the server
/// sends one, else by its backend key slot; display names only break ties for
/// older payloads that carry no id.
fn row_owner(state: &State, snapshot: &Snapshot, model: &ModelEntry) -> RowOwner {
    let group_or = |fallback: &str| {
        if model.group.is_empty() {
            fallback.to_string()
        } else {
            model.group.clone()
        }
    };
    if model.provider != "custom" {
        let slot = model.provider.as_str();
        let known = is_builtin(slot) && !key_only(slot);
        if known && (snapshot.keys.get(slot) || state.chosen == slot) {
            return RowOwner {
                id: slot.to_string(),
                label: label_for(slot).to_string(),
                listed: true,
            };
        }
        let label = if known {
            label_for(slot).to_string()
        } else {
            group_or(slot)
        };
        return models_only(slot, label);
    }
    let stable = model.provider_id.as_deref().filter(|id| !id.is_empty());
    let provider = match stable {
        Some(id) => snapshot.custom.iter().find(|p| p.id == id),
        None => {
            let mut named = snapshot
                .custom
                .iter()
                .filter(|p| p.display_name == model.group);
            match (named.next(), named.next()) {
                (Some(provider), None) => Some(provider),
                _ => None,
            }
        }
    };
    let Some(provider) = provider else {
        return match stable {
            Some(id) => models_only(&format!("custom:{id}"), group_or("Custom provider")),
            None => models_only(
                &format!("group:{}", model.group),
                group_or("Custom provider"),
            ),
        };
    };
    let account = |id: &str, label: &str| RowOwner {
        id: id.into(),
        label: label.into(),
        listed: true,
    };
    match provider.managed_by.as_deref() {
        None => RowOwner {
            id: format!("custom:{}", provider.id),
            label: provider.display_name.clone(),
            listed: true,
        },
        // Mirrors when `provider_rows` lists the sign-in rows.
        Some("codex")
            if snapshot.codex.as_ref().is_some_and(|codex| {
                codex.connected || codex.pending_login || state.chosen == "codex"
            }) =>
        {
            account("codex", "ChatGPT subscription")
        }
        Some("claude")
            if snapshot.claude.as_ref().is_some_and(|claude| {
                claude.connected
                    || claude.needs_relogin
                    || claude.pending_login
                    || state.chosen == "claude"
            }) =>
        {
            account("claude", "Claude")
        }
        Some(_) => models_only(
            &format!("custom:{}", provider.id),
            provider.display_name.clone(),
        ),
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
    // Rows a search keeps for their models: a matching model (alias ids
    // included) or an override holding an unapplied draft or an error.
    let mut kept = std::collections::BTreeSet::new();
    let mut seen = std::collections::BTreeSet::new();
    for model in &snapshot.models {
        let owner = row_owner(state, snapshot, model);
        if !query.is_empty()
            && [&model.label, &model.id, &model.group, &model.genai_name]
                .into_iter()
                .any(|value| matches(value))
        {
            kept.insert(owner.id.clone());
        }
        let key = &model.genai_name;
        if !model.dispatchable || !seen.insert(key.clone()) {
            continue;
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
        let status = state.status(&format!("context:{key}"));
        if status.dirty || status.error.is_some() {
            kept.insert(owner.id.clone());
        }
        if !owner.listed {
            match data.models_only.iter_mut().find(|row| row.id == owner.id) {
                Some(row) => row.model_count += 1,
                None => data.models_only.push(ModelsOnlyRow {
                    id: owner.id.clone(),
                    label: owner.label.clone(),
                    model_count: 1,
                }),
            }
        }
        let model_id = if owner.id.starts_with("custom:") {
            model
                .id
                .split_once("::")
                .map_or(model.id.as_str(), |(_, raw)| raw)
        } else {
            &model.id
        };
        data.contexts.push(ContextRow {
            key: key.clone(),
            model_id: model_id.to_string(),
            label: model.label.clone(),
            provider: owner.id,
            max_tokens: draft.max,
            compact_threshold: draft.threshold,
            retain_percent: draft.retain,
            max_output_tokens: draft.output,
            inherited: [
                format!("Inherited · {}", defaults.max_tokens),
                format!("Inherited · {}", defaults.compact_threshold),
                format!("Inherited · {} tokens", defaults.compact_tail_tokens),
                output_limit_label(snapshot.context.discovered.get(key)),
            ],
            has_override: snapshot.context.overrides.contains_key(key),
            status,
        });
    }
    data.models_only
        .retain(|row| matches(&row.label) || kept.contains(&row.id));
    data.catalog = PROVIDERS
        .iter()
        .filter(|p| matches(p.label))
        .map(|p| (p.id.to_string(), p.label.to_string()))
        .collect();
    data.builtins = PROVIDERS
        .iter()
        .map(|p| (p.id, p.label))
        .filter(|(id, label)| {
            (snapshot.keys.get(id) || state.chosen == *id) && (matches(label) || kept.contains(*id))
        })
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
            checklist: checklist_view(state, snapshot, id),
            models: snapshot
                .models
                .iter()
                .filter(|model| model.provider == *id)
                .map(|model| CatalogModel {
                    id: model.id.clone(),
                    label: model.label.clone(),
                })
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
                    || provider.models.iter().any(|model| matches(&model.model_id))
                    || kept.contains(&format!("custom:{}", provider.id)))
        })
        .map(|provider| {
            let row = format!("custom:{}", provider.id);
            CustomProviderRow {
                id: provider.id.clone(),
                label: provider.display_name.clone(),
                url: provider.base_url.clone(),
                protocol: provider.wire_protocol.clone(),
                configured: provider.has_key,
                key: state.keys.get(&row).cloned().unwrap_or_default(),
                model_count: provider.models.len(),
                status: state.status(&row),
                checklist: checklist_view(state, snapshot, &row).unwrap_or_default(),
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

/// Blank output-limit default: the reported limit, else the provider's.
fn output_limit_label(discovered: Option<&DiscoveredContextDefaults>) -> String {
    match discovered.and_then(|d| d.max_output_tokens) {
        Some(n) => format!("Inherited · {n}"),
        None => "Provider default".into(),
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

    fn custom_provider() -> crate::models::CustomProvider {
        serde_json::from_value(serde_json::json!({
            "id": "or", "display_name": "OpenRouter", "base_url": "https://openrouter.ai/api/v1/",
            "wire_protocol": "openai", "has_key": true, "created_at": 0,
            "models": [
                {"id": "r1", "provider_id": "or", "model_id": "qwen/coder", "display_label": "qwen/coder", "created_at": 0},
                {"id": "r2", "provider_id": "or", "model_id": "sakana/fugu", "display_label": "Fugu", "created_at": 0},
                {"id": "r3", "provider_id": "or", "model_id": "mine/typed", "display_label": "mine/typed", "created_at": 0}
            ],
            "discovery": {
                "discovered_at": 100, "models": ["new/one", "qwen/coder", "zed/other"],
                "new_models": ["new/one"], "retired": ["sakana/fugu"]
            }
        }))
        .unwrap()
    }

    fn with_custom() -> State {
        let mut state = loaded(None);
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.custom = vec![custom_provider()];
        state.row = "custom:or".into();
        state
    }

    #[test]
    fn custom_entries_expose_input_switches_from_get_models() {
        let mut state = with_custom();
        let entry: ModelEntry = serde_json::from_value(serde_json::json!({
            "id": "openai::qwen/coder", "genai_name": "openai::qwen/coder", "provider": "custom",
            "provider_id": "or", "label": "qwen/coder", "dispatchable": true,
            "input_modalities": {
                "image": {"enabled": true, "source": "override"},
                "pdf": {"enabled": false, "source": "builtin"},
                "audio": {"enabled": false, "source": "unsupported"}
            }
        }))
        .unwrap();
        state.snapshot.as_mut().unwrap().models.push(entry);
        let view = checklist_view(&state, state.snapshot.as_ref().unwrap(), "custom:or").unwrap();
        let coder = view.enabled.iter().find(|r| r.id == "qwen/coder").unwrap();
        let inputs = coder
            .inputs
            .as_ref()
            .expect("registered model has switches");
        assert_eq!(inputs.model, "openai::qwen/coder");
        let data = project(&state);
        let context = data
            .contexts
            .iter()
            .find(|c| c.key == inputs.model)
            .unwrap();
        assert_eq!(
            (context.provider.as_str(), context.model_id.as_str()),
            ("custom:or", coder.id.as_str())
        );
        let html = html(data);
        assert!(html.contains("aria-label=\"Overrides for qwen/coder\""));
        assert!(!html.contains("aria-label=\"Overrides for sakana/fugu\""));
        assert_eq!(inputs.switches[0].forced, Some(true));
        assert_eq!(inputs.switches[1].forced, None);
        assert!(inputs.switches[2].unsupported);
        assert_eq!(inputs.toggled(0), [None, None, None]);
        assert_eq!(inputs.toggled(1), [Some(true), Some(true), None]);
        let fugu = view.enabled.iter().find(|r| r.id == "sakana/fugu").unwrap();
        assert!(fugu.inputs.is_none(), "no registry entry, no switches");
        assert!(!coder.inputs_busy);
        state
            .guards
            .begin(&inputs_target("custom:or", "openai::qwen/coder"));
        let view = checklist_view(&state, state.snapshot.as_ref().unwrap(), "custom:or").unwrap();
        let coder = view.enabled.iter().find(|r| r.id == "qwen/coder").unwrap();
        assert!(coder.inputs_busy, "its own save disables its switches");
        assert!(view
            .enabled
            .iter()
            .filter(|r| r.id != "qwen/coder")
            .all(|r| !r.inputs_busy));
        assert_eq!(view.inputs_error, None);
    }

    #[test]
    fn custom_provider_checklist_groups_tags_and_counts() {
        let state = with_custom();
        let data = project(&state);
        let row = &data.custom[0];
        assert_eq!(row.model_count, 3);
        let view = &row.checklist;
        let enabled: Vec<_> = view
            .enabled
            .iter()
            .map(|r| (r.id.as_str(), r.tag, r.label.as_deref()))
            .collect();
        assert_eq!(
            enabled,
            [
                ("mine/typed", Some(checklist::ModelTag::Manual), None),
                ("qwen/coder", None, None),
                (
                    "sakana/fugu",
                    Some(checklist::ModelTag::Retired),
                    Some("Fugu")
                ),
            ]
        );
        assert_eq!(view.other_total, 2);
        assert!(view.discovery.starts_with("Discovered 3 models · "));
        assert!(view.can_add && view.can_discover);
        let html = html(data);
        assert!(html.contains("Rediscover models"));
        assert!(html.contains("Replace API key"));
        assert!(html.contains("Remove provider…"));
        assert!(!html.contains("Remove model…"));
        assert!(!html.contains("Display label"));
    }

    #[test]
    fn checklist_edits_guard_close_and_discard_reverts() {
        let mut state = with_custom();
        assert!(state.edit_checklist("custom:or", |draft, items, _| {
            draft.set_checked(items, "zed/other", true);
            draft.set_checked(items, "qwen/coder", false);
        }));
        let targets = state.targets();
        let target = targets.iter().find(|t| t.id == "models:custom:or").unwrap();
        assert!(target.dirty, "staged checklist edits trip the close prompt");
        assert_eq!(target.label, "Models");
        let view = project(&state).custom[0].checklist.clone();
        assert_eq!((view.added, view.removed), (1, 1));
        let confirmation = super::super::actions::removal_confirmation(&state, "custom:or");
        assert!(confirmation.unwrap().starts_with("Remove 1 custom model?"));
        assert!(state.discard("models:custom:or"));
        assert!(state.checklists.is_empty());
        let view = project(&state).custom[0].checklist.clone();
        assert_eq!((view.added, view.removed), (0, 0));
        state.edit_checklist("custom:or", |draft, items, _| {
            draft.set_checked(items, "zed/other", true);
            draft.set_checked(items, "zed/other", false);
        });
        assert!(
            state.checklists.is_empty(),
            "a net-zero edit leaves nothing staged"
        );
        assert!(!state.targets().iter().any(|t| t.dirty));
    }

    #[test]
    fn builtin_catalog_becomes_a_hide_show_checklist() {
        let mut state = loaded(None);
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.keys.openai = true;
        snapshot.catalogs.insert(
            "openai".into(),
            serde_json::from_value(serde_json::json!({
                "discovered_at": 50,
                "models": [
                    {"id": "openai::a", "label": "A", "hidden": false, "listed": true, "new": false, "retired": false},
                    {"id": "openai::b", "label": "openai::b", "hidden": true, "listed": true, "new": true, "retired": false}
                ]
            }))
            .unwrap(),
        );
        state.edit_checklist("openai", |draft, items, _| {
            draft.set_checked(items, "openai::b", true);
            draft.set_checked(items, "openai::a", false);
        });
        let data = project(&state);
        let row = data.builtins.iter().find(|r| r.id == "openai").unwrap();
        let view = row.checklist.clone().unwrap();
        assert!(!view.can_add, "built-ins have no add-by-ID");
        assert_eq!(view.enabled[0].label.as_deref(), Some("A"));
        assert_eq!(view.other_total, 1);
        let source = state
            .snapshot
            .as_ref()
            .unwrap()
            .checklist("openai")
            .unwrap();
        let (add, remove) = state.checklists["openai"].reconcile(&source.items, &source.items);
        assert_eq!(
            (add, remove),
            (vec!["openai::b".to_string()], vec!["openai::a".to_string()])
        );
        assert!(super::super::actions::removal_confirmation(&state, "openai").is_none());
        let jev_like = project(&loaded(None));
        assert!(jev_like.builtins.iter().all(|r| r.checklist.is_none()));
    }

    fn entry(value: serde_json::Value) -> ModelEntry {
        serde_json::from_value(value).unwrap()
    }

    fn custom_entry(genai: &str, provider_id: Option<&str>, group: &str) -> ModelEntry {
        entry(serde_json::json!({
            "id": genai, "genai_name": genai, "provider": "custom", "provider_id": provider_id,
            "label": genai, "group": group, "dispatchable": true,
        }))
    }

    /// Custom providers sharing one display name, a sign-in-owned one, one
    /// owned by an unknown manager, and models of every ownership.
    fn with_owners() -> State {
        let mut state = with_custom();
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.keys.set("anthropic", true);
        let provider = |id: &str, name: &str, managed: Option<&str>| {
            let mut provider = custom_provider();
            provider.id = id.into();
            provider.display_name = name.into();
            provider.managed_by = managed.map(String::from);
            provider
        };
        snapshot.custom.extend([
            provider("or2", "OpenRouter", None),
            provider("cx", "ChatGPT", Some("codex")),
            provider("mg", "Managed", Some("operator")),
        ]);
        snapshot.codex =
            Some(serde_json::from_value(serde_json::json!({"connected": true})).unwrap());
        snapshot.models.extend([
            custom_entry("openai::a", Some("or"), "OpenRouter"),
            custom_entry("openai::b", Some("or2"), "OpenRouter"),
            custom_entry("openai_resp::c", Some("cx"), "ChatGPT"),
            custom_entry("openai::d", Some("mg"), "Managed"),
            custom_entry("openai::e", Some("gone"), "Gone"),
            custom_entry("openai::f", None, "Managed"),
            custom_entry("openai::g", None, "OpenRouter"),
            entry(serde_json::json!({
                "id": "mistral-x", "genai_name": "mistral-x", "provider": "mistral",
                "label": "Mistral X", "group": "Mistral", "dispatchable": true,
            })),
        ]);
        state
    }

    fn owner(data: &ModelsProvidersData, key: &str) -> String {
        data.contexts
            .iter()
            .find(|context| context.key == key)
            .map(|context| context.provider.clone())
            .unwrap_or_else(|| panic!("no override row for {key}"))
    }

    #[test]
    fn overrides_project_onto_rows_by_stable_provider_id_then_backend_slot() {
        let mut state = with_owners();
        let data = project(&state);
        for (key, row) in [
            ("haiku", "anthropic"),
            // Same display name, separate providers: the id decides.
            ("openai::a", "custom:or"),
            ("openai::b", "custom:or2"),
            ("openai_resp::c", "codex"),
            ("openai::d", "models-only:custom:mg"),
            ("openai::e", "models-only:custom:gone"),
            // Older payloads carry no id: a unique name resolves, a shared one
            // is never guessed.
            ("openai::f", "models-only:custom:mg"),
            ("openai::g", "models-only:group:OpenRouter"),
            ("mistral-x", "models-only:mistral"),
        ] {
            assert_eq!(owner(&data, key), row, "{key}");
        }
        let models_only: Vec<_> = data
            .models_only
            .iter()
            .map(|row| (row.id.as_str(), row.label.as_str(), row.model_count))
            .collect();
        assert_eq!(
            models_only,
            [
                ("models-only:custom:mg", "Managed", 2),
                ("models-only:custom:gone", "Gone", 1),
                ("models-only:group:OpenRouter", "OpenRouter", 1),
                ("models-only:mistral", "Mistral", 1),
            ]
        );
        assert!(
            data.custom
                .iter()
                .all(|row| row.id != "mg" && row.id != "cx"),
            "managed providers gain no editable row"
        );
        let reachable = |data: &ModelsProvidersData| {
            let rows: Vec<String> = provider_rows(data).into_iter().map(|row| row.id).collect();
            data.contexts
                .iter()
                .filter(|context| !rows.contains(&context.provider))
                .map(|context| context.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(reachable(&data), Vec::<String>::new());
        // Signed out of the subscription: its models keep a read-only row.
        state.snapshot.as_mut().unwrap().codex = None;
        let data = project(&state);
        assert_eq!(owner(&data, "openai_resp::c"), "models-only:custom:cx");
        assert_eq!(reachable(&data), Vec::<String>::new());
        state.row = "models-only:custom:cx".into();
        let html = html(project(&state));
        assert!(html.contains("Models only · 1 models"));
        assert!(html.contains("Overrides for openai_resp::c"));
        assert!(!html.contains("Remove provider…"));
        assert!(!html.contains("type=\"password\""));
    }

    #[test]
    fn search_keeps_rows_reachable_by_model_alias_and_unapplied_override_draft() {
        let mut state = with_custom();
        let snapshot = state.snapshot.as_mut().unwrap();
        snapshot.keys.set("anthropic", true);
        snapshot.keys.set("openai", true);
        snapshot.models.extend([
            // Shares haiku's genai name: one override row, two searchable ids.
            entry(serde_json::json!({
                "id": "anthropic::haiku-alias", "genai_name": "haiku", "provider": "anthropic",
                "label": "Haiku alias", "dispatchable": true,
            })),
            custom_entry("openai::qwen/coder", Some("or"), "OpenRouter"),
        ]);
        state.query = "alias".into();
        let data = project(&state);
        let builtins: Vec<_> = data.builtins.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(builtins, ["anthropic"]);
        assert!(data.custom.is_empty());
        let haiku: Vec<_> = data.contexts.iter().filter(|c| c.key == "haiku").collect();
        assert_eq!(haiku.len(), 1);
        assert_eq!(haiku[0].provider, "anthropic");
        // An unapplied override keeps its provider listed through the search.
        let key = "openai::qwen/coder";
        state.contexts.insert(
            key.into(),
            ContextDraft {
                max: "9000".into(),
                ..ContextDraft::new(Default::default())
            },
        );
        assert!(state.guards.edit(&format!("context:{key}"), true));
        let data = project(&state);
        assert_eq!(data.custom.len(), 1);
        let draft = data.contexts.iter().find(|c| c.key == key).unwrap();
        assert_eq!(
            (draft.provider.as_str(), draft.max_tokens.as_str()),
            ("custom:or", "9000")
        );
        assert!(draft.status.dirty);
        state.row = "custom:or".into();
        assert!(html(project(&state)).contains("value=\"9000\""));
    }

    #[test]
    fn only_openai_wire_custom_providers_offer_rediscovery() {
        for (protocol, discover) in [
            ("openai", true),
            ("openai_resp", true),
            ("anthropic", false),
            ("gemini", false),
        ] {
            let mut state = with_custom();
            state.snapshot.as_mut().unwrap().custom[0].wire_protocol = protocol.into();
            let view = project(&state).custom[0].checklist.clone();
            assert_eq!(view.can_discover, discover, "{protocol}");
            assert_eq!(
                html(project(&state)).contains("Rediscover models"),
                discover
            );
        }
    }

    #[test]
    fn large_custom_catalog_projects_in_linear_time() {
        let mut provider = custom_provider();
        let ids: Vec<String> = (0..20_000).map(|n| format!("vendor/model-{n}")).collect();
        provider.models = ids
            .iter()
            .rev()
            .map(|id| crate::models::CustomModel {
                model_id: id.clone(),
                display_label: id.clone(),
                ..provider.models[0].clone()
            })
            .collect();
        let discovery = provider.discovery.as_mut().unwrap();
        discovery.models = ids.clone();
        discovery.new_models = ids.clone();
        let started = std::time::Instant::now();
        let source = super::super::state::custom_checklist(&provider);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(source.items.len(), 20_000);
        assert!(source.items.iter().all(|item| item.saved && item.new));
    }
}
