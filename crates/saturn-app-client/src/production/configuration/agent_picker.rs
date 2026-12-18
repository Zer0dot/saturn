use std::collections::HashSet;

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::{
    ModelPicker, ModelPickerDisplay, ModelPickerIntent, ModelPickerRow,
};
use saturn_app_client::surfaces::settings::providers::ladder::EFFORTS;
use saturn_app_client::ui::EditorState;

use super::draft::{AgentPatch, AgentValues, SavePart};
use super::lifecycle::Target;
use super::transport::{override_ref, Context};
use crate::models::{AgentNode, AgentStatus, ModelEntry, ModelsState, TierModelsState, ToastKind};
use crate::net::api;
use crate::production::conversation::model_pick::{self, Binding, Pick};

const ID: &str = "production-agent-model-picker";

fn effective_model<'a>(values: &'a AgentValues, tiers: &'a TierModelsState) -> &'a str {
    if let Some(tier) = values.model_tier.as_deref().and_then(model_pick::tier_name) {
        model_pick::tier_model(tiers, tier)
    } else if let Some(model) = values.model.as_deref().filter(|model| !model.is_empty()) {
        model
    } else {
        model_pick::tier_model(tiers, tiers.default_tier)
    }
}

fn catalog_entry<'a>(models: &'a ModelsState, model: &str) -> Option<&'a ModelEntry> {
    model_pick::entry(models, model).or_else(|| {
        models
            .models
            .iter()
            .find(|entry| entry.genai_name == model && !entry.provider.eq_ignore_ascii_case("jev"))
    })
}

fn dispatchable(models: &ModelsState, id: &str) -> bool {
    catalog_entry(models, id).is_some_and(|entry| entry.dispatchable)
}

fn display(
    values: &AgentValues,
    models: &ModelsState,
    tiers: &TierModelsState,
    disabled: bool,
) -> ModelPickerDisplay {
    let tier = values.model_tier.as_deref().and_then(model_pick::tier_name);
    let direct = values.model.as_deref().filter(|model| !model.is_empty());
    let inherited = tier.is_none() && direct.is_none();
    let binding = match (tier, direct) {
        (Some(tier), _) => Binding::Tier(tier),
        (None, Some(model)) => Binding::Model(model.into()),
        (None, None) => Binding::Tier(tiers.default_tier),
    };
    let pick = Pick {
        binding,
        effort: values.effort.clone(),
    };
    let model = effective_model(values, tiers);
    let mut view = model_pick::display_with_entry(
        ID,
        &pick,
        models,
        tiers,
        disabled,
        catalog_entry(models, model),
    );
    view.tiers.retain(|row| {
        model_pick::tier_name(&row.value)
            .is_some_and(|tier| dispatchable(models, model_pick::tier_model(tiers, tier)))
    });
    if inherited {
        for row in &mut view.tiers {
            row.selected = false;
        }
        view.label = "Canvas default".into();
        if !model.is_empty() {
            view.label = format!("Canvas default · {model}");
        }
    }
    let default = model_pick::tier_model(tiers, tiers.default_tier);
    if dispatchable(models, default) {
        view.tiers.insert(
            0,
            ModelPickerRow {
                value: String::new(),
                title: "Canvas default".into(),
                detail: Some(default.into()),
                selected: inherited,
            },
        );
    }
    view
}

fn patch(
    baseline: &AgentValues,
    intent: &ModelPickerIntent,
    models: &ModelsState,
    tiers: &TierModelsState,
) -> Option<AgentPatch> {
    if !models.loaded || !tiers.loaded {
        return None;
    }
    let mut next = baseline.clone();
    match intent {
        ModelPickerIntent::Tier(value) if value.is_empty() => {
            next.model = None;
            next.model_tier = None;
        }
        ModelPickerIntent::Tier(value) => {
            let tier = model_pick::tier_name(value)?;
            next.model = None;
            next.model_tier = Some(tier.as_str().into());
        }
        ModelPickerIntent::Model(id) => {
            if !model_pick::entry(models, id).is_some_and(|entry| entry.dispatchable) {
                return None;
            }
            next.model = Some(id.clone());
            next.model_tier = None;
        }
        ModelPickerIntent::Effort(value) => {
            let entry = catalog_entry(models, effective_model(baseline, tiers))?;
            let levels = entry.effort_levels();
            if if value.is_empty() {
                levels.is_empty()
            } else {
                !EFFORTS.iter().any(|(id, _)| id == value) || !levels.contains(value)
            } {
                return None;
            }
            next.effort = (!value.is_empty()).then(|| value.clone());
            return next.patch(baseline, true, SavePart::Model);
        }
    }
    let model = effective_model(&next, tiers);
    if !dispatchable(models, model) || same_binding(baseline, &next) {
        return None;
    }
    if next.effort.as_ref().is_some_and(|effort| {
        !catalog_entry(models, model).is_some_and(|entry| entry.effort_levels().contains(effort))
    }) {
        next.effort = None;
    }
    next.patch(baseline, true, SavePart::Model)
}

fn same_binding(a: &AgentValues, b: &AgentValues) -> bool {
    a.model == b.model && a.model_tier == b.model_tier && a.effort == b.effort
}

fn writable(node: &AgentNode) -> bool {
    !node.id.starts_with("local-") && !node.is_ephemeral() && node.status != AgentStatus::Terminated
}

pub(super) fn view(
    context: Context,
    models: Signal<ModelsState>,
    tiers: Signal<TierModelsState>,
    chat_ready: Callback<String, bool>,
    pending: Signal<HashSet<String>>,
) -> Element {
    let selected = context.ui.read().selected_node.clone();
    let Some(id) = selected else {
        return rsx! {};
    };
    if !context.graph.read().nodes.get(&id).is_some_and(writable) {
        return rsx! {};
    }
    let state = context.state.read();
    let session = state.life.session;
    let draft = state.agents.get(&id);
    let baseline = draft
        .filter(|draft| draft.hydrated)
        .map(|draft| draft.baseline.clone());
    let disabled = !context.in_session(session)
        || state.life.busy(&Target::Agent(id.clone()))
        || context.agent_reads.read().contains_key(&id)
        || !chat_ready.call(id.clone());
    let (catalog, tier_models) = (models.read(), tiers.read());
    let display = if let Some(values) = &baseline {
        display(
            values,
            &catalog,
            &tier_models,
            disabled || !catalog.loaded || !tier_models.loaded,
        )
    } else {
        ModelPickerDisplay {
            id: ID.into(),
            label: if draft.is_none_or(|draft| draft.loading) {
                "Loading model…"
            } else {
                "Model unavailable"
            }
            .into(),
            disabled: true,
            ..Default::default()
        }
    };
    rsx! {
        ModelPicker { key: "{session}:{id}", display, subject: "this chat", on_intent: move |intent| {
            let Some(baseline) = &baseline else { return };
            let source = Picker { context, models, tiers, chat_ready, pending };
            source.save(session, id.clone(), baseline, intent);
        } }
    }
}

#[derive(Clone, Copy)]
struct Picker {
    context: Context,
    models: Signal<ModelsState>,
    tiers: Signal<TierModelsState>,
    chat_ready: Callback<String, bool>,
    pending: Signal<HashSet<String>>,
}

impl Picker {
    fn selected(self, session: u64, id: &str) -> bool {
        self.context.in_session(session)
            && self.context.selected().as_deref() == Some(id)
            && self
                .context
                .graph
                .peek()
                .nodes
                .get(id)
                .is_some_and(writable)
    }

    fn save(mut self, session: u64, id: String, baseline: &AgentValues, intent: ModelPickerIntent) {
        let mut context = self.context;
        if !self.selected(session, &id)
            || !self.chat_ready.call(id.clone())
            || context.agent_reads.peek().contains_key(&id)
            || context
                .state
                .peek()
                .agents
                .get(&id)
                .is_none_or(|draft| !draft.hydrated || !same_binding(baseline, &draft.baseline))
        {
            return;
        }
        let Some(expected) = patch(baseline, &intent, &self.models.peek(), &self.tiers.peek())
        else {
            return;
        };
        let Some(ticket) = context
            .state
            .write()
            .life
            .begin_write(Target::Agent(id.clone()))
        else {
            return;
        };
        self.pending.write().insert(id.clone());
        let baseline = baseline.clone();
        spawn(async move {
            let result = async {
                if !self.selected(session, &id) {
                    return Ok(None);
                }
                let current = api::fetch_agent(&id)
                    .await
                    .map_err(|_| "Could not verify the current model.")?;
                if !self.selected(session, &id) {
                    return Ok(None);
                }
                let current = AgentValues::from_response(baseline.name.clone(), current);
                if !same_binding(&baseline, &current) {
                    reconcile(context, &id, current);
                    return Err("Model or effort changed elsewhere. Choose again.");
                }
                if patch(&current, &intent, &self.models.peek(), &self.tiers.peek()).as_ref()
                    != Some(&expected)
                {
                    return Err("Model options changed. Choose again.");
                }
                api::update_agent(
                    &id,
                    None,
                    None,
                    override_ref(&expected.model),
                    override_ref(&expected.model_tier),
                    override_ref(&expected.effort),
                    Default::default(),
                )
                .await
                .map(|response| Some(AgentValues::from_response(current.name, response)))
                .map_err(|_| "Could not confirm the model change.")
            }
            .await;
            self.pending.write().remove(&id);
            if !context.valid(&ticket, true) {
                return;
            }
            let refresh = result.is_err();
            match result {
                Ok(Some(values)) => reconcile(context, &id, values),
                Err(message) if self.selected(session, &id) => {
                    context.toasts.write().push(ToastKind::Error, message);
                }
                _ => {}
            }
            {
                let mut state = context.state.write();
                state.life.finish_write(&ticket, false);
                state.sync_dirty();
            }
            // A lost PUT response may have committed; do not retry it blindly.
            if refresh && self.selected(session, &id) {
                context.load_agent(id, true);
            }
        });
    }
}

fn reconcile(mut context: Context, id: &str, values: AgentValues) {
    if let Some(node) = context.graph.write().nodes.get_mut(id) {
        node.model = values.model.clone();
        node.model_tier = values.model_tier.clone();
        node.reasoning_effort = values.effort.clone();
    }
    let mut state = context.state.write();
    if let Some(draft) = state.agents.get_mut(id) {
        rebase_draft(draft, values);
    }
}

fn rebase_draft(draft: &mut super::data::AgentDraft, canonical: AgentValues) {
    let conflict = draft
        .values
        .pending_conflict(&draft.baseline, &canonical, SavePart::Model);
    draft
        .values
        .reconcile(&draft.baseline, &canonical, SavePart::Model);
    draft.baseline = canonical;
    if conflict {
        draft.notice = Some(
            "Agent configuration changed elsewhere. Draft kept; reset before applying.".into(),
        );
        draft.state = EditorState::Conflict;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{TierModels, TierName};

    fn models() -> ModelsState {
        let model = |id: &str, provider: &str, dispatchable, levels: &[&str]| ModelEntry {
            id: id.into(),
            label: id.into(),
            genai_name: id.into(),
            provider: provider.into(),
            group: provider.into(),
            provider_id: None,
            dispatchable,
            supports_images: true,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_efforts: Some(levels.iter().map(|level| level.to_string()).collect()),
            input_modalities: None,
        };
        ModelsState {
            loaded: true,
            models: vec![
                model("fast-model", "google", true, &[]),
                model("normal-model", "openai", true, &["low", "high"]),
                model("keyless", "anthropic", false, &["high"]),
                model("scorer", "jev", true, &["low"]),
                model("other-model", "openai", true, &["high"]),
            ],
        }
    }

    fn tiers() -> TierModelsState {
        TierModelsState {
            loaded: true,
            default_tier: TierName::Cheap,
            tiers: TierModels {
                cheap: "fast-model".into(),
                normal: "normal-model".into(),
                powerful: "keyless".into(),
                efforts: None,
            },
            ..Default::default()
        }
    }

    fn existing(model: Option<&str>, tier: Option<&str>, effort: Option<&str>) -> AgentValues {
        let mut values = AgentValues {
            name: "Agent".into(),
            model: model.map(String::from),
            model_tier: tier.map(String::from),
            effort: effort.map(String::from),
            instructions: "Keep these instructions.".into(),
            ..Default::default()
        };
        values.scouts.skill.model = Some("scorer".into());
        values
    }

    #[test]
    fn canvas_default_stays_distinct_from_an_explicit_tier() {
        let models = models();
        let tiers = tiers();
        let inherited = existing(None, None, None);
        let view = display(&inherited, &models, &tiers, false);
        assert_eq!(view.label, "Canvas default · fast-model");
        assert!(view.tiers[0].selected);
        assert!(view.efforts.is_empty());
        assert!(patch(
            &inherited,
            &ModelPickerIntent::Tier("".into()),
            &models,
            &tiers
        )
        .is_none());
        let explicit = existing(None, Some("cheap"), None);
        let change = patch(
            &explicit,
            &ModelPickerIntent::Tier("".into()),
            &models,
            &tiers,
        )
        .unwrap();
        assert_eq!(override_ref(&change.model), Some(None));
        assert_eq!(override_ref(&change.model_tier), Some(None));
        assert_eq!(override_ref(&change.effort), None);
        assert!(change.instructions.is_none());
        assert_eq!(override_ref(&change.scouts.skill.model), None);
    }

    #[test]
    fn choices_patch_the_pair_and_only_reset_incompatible_effort() {
        let models = models();
        let tiers = tiers();
        let direct = existing(Some("other-model"), None, Some("high"));
        let tier = patch(
            &direct,
            &ModelPickerIntent::Tier("normal".into()),
            &models,
            &tiers,
        )
        .unwrap();
        assert_eq!(override_ref(&tier.model), Some(None));
        assert_eq!(override_ref(&tier.model_tier), Some(Some("normal")));
        assert_eq!(override_ref(&tier.effort), None);
        let bound = existing(None, Some("normal"), Some("high"));
        let model = patch(
            &bound,
            &ModelPickerIntent::Model("fast-model".into()),
            &models,
            &tiers,
        )
        .unwrap();
        assert_eq!(override_ref(&model.model), Some(Some("fast-model")));
        assert_eq!(override_ref(&model.model_tier), Some(None));
        assert_eq!(override_ref(&model.effort), Some(None));
        let effort = patch(
            &bound,
            &ModelPickerIntent::Effort("".into()),
            &models,
            &tiers,
        )
        .unwrap();
        assert_eq!(override_ref(&effort.model), None);
        assert_eq!(override_ref(&effort.model_tier), None);
        assert_eq!(override_ref(&effort.effort), Some(None));
    }

    #[test]
    fn stale_or_unsupported_options_do_not_turn_into_other_writes() {
        let models = models();
        let tiers = tiers();
        let bound = existing(Some("normal-model"), None, Some("high"));
        for intent in [
            ModelPickerIntent::Tier("powerful".into()),
            ModelPickerIntent::Model("gone".into()),
            ModelPickerIntent::Model("keyless".into()),
            ModelPickerIntent::Model("scorer".into()),
            ModelPickerIntent::Effort("max".into()),
            ModelPickerIntent::Model("normal-model".into()),
            ModelPickerIntent::Effort("high".into()),
        ] {
            assert!(
                patch(&bound, &intent, &models, &tiers).is_none(),
                "{intent:?}"
            );
        }
        let unknown = existing(Some("old-operator-pin"), None, None);
        let view = display(&unknown, &models, &tiers, false);
        assert_eq!(view.label, "old-operator-pin");
        assert!(view.efforts.is_empty());
        assert!(view.tiers.iter().all(|row| !row.selected));
    }

    #[test]
    fn missing_subscription_pin_requires_explicit_byok_selection() {
        let mut models = models();
        let tiers = tiers();
        let byok = models
            .models
            .iter_mut()
            .find(|m| m.provider == "anthropic")
            .unwrap();
        byok.id = "claude-opus-4-8".into();
        byok.genai_name = byok.id.clone();
        byok.dispatchable = true;
        let pin = "anthropic::claude-opus-4-8";
        let bound = existing(Some(pin), None, None);
        let view = display(&bound, &models, &tiers, false);
        assert_eq!(view.label, pin);
        assert!(view.tiers.iter().all(|row| !row.selected));
        assert!(view
            .groups
            .iter()
            .flat_map(|g| &g.models)
            .all(|row| !row.selected));
        let intent = ModelPickerIntent::Model("claude-opus-4-8".into());
        let change = patch(&bound, &intent, &models, &tiers).unwrap();
        assert_eq!(override_ref(&change.model), Some(Some("claude-opus-4-8")));
    }

    #[test]
    fn stored_genai_names_share_catalog_capabilities_without_rewriting_the_pin() {
        let mut models = models();
        models
            .models
            .iter_mut()
            .find(|entry| entry.id == "normal-model")
            .unwrap()
            .genai_name = "openai_resp::normal-model".into();
        let mut tiers = tiers();
        tiers.tiers.normal = "openai_resp::normal-model".into();
        let pinned = existing(Some("openai_resp::normal-model"), None, None);
        let view = display(&pinned, &models, &tiers, false);
        assert!(view.tiers.iter().any(|row| row.value == "normal"));
        assert!(view.efforts.iter().any(|row| row.value == "high"));
        let effort = patch(
            &pinned,
            &ModelPickerIntent::Effort("high".into()),
            &models,
            &tiers,
        )
        .unwrap();
        assert_eq!(override_ref(&effort.model), None);
        assert_eq!(override_ref(&effort.effort), Some(Some("high")));
        assert!(patch(
            &pinned,
            &ModelPickerIntent::Tier("normal".into()),
            &models,
            &tiers
        )
        .is_some());
    }

    #[test]
    fn picker_save_rebases_unrelated_loadout_edits_without_applying_them() {
        let mut draft = super::super::data::AgentDraft::new(&AgentNode::new(
            "a".into(),
            "Agent".into(),
            None,
            None,
            None,
        ));
        draft.baseline = existing(None, None, None);
        draft.values = draft.baseline.clone();
        draft.values.name = "Draft name".into();
        draft.values.instructions = "Draft instructions".into();
        let canonical = existing(Some("normal-model"), None, Some("high"));
        rebase_draft(&mut draft, canonical.clone());
        assert!(draft.state == EditorState::Ready);
        assert_eq!(draft.baseline, canonical);
        assert_eq!(draft.values.name, "Draft name");
        assert_eq!(draft.values.instructions, "Draft instructions");
        let remaining = draft
            .values
            .patch(&draft.baseline, true, SavePart::Configuration)
            .unwrap();
        assert_eq!(remaining.name.as_deref(), Some("Draft name"));
        assert_eq!(override_ref(&remaining.model), None);
        assert_eq!(override_ref(&remaining.effort), None);

        draft.values.model = Some("other-model".into());
        rebase_draft(&mut draft, existing(None, Some("cheap"), None));
        assert!(draft.state == EditorState::Conflict);
        assert_eq!(draft.values.model.as_deref(), Some("other-model"));
        assert_eq!(draft.baseline.model_tier.as_deref(), Some("cheap"));
    }
}
