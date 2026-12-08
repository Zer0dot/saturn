//! New-chat model pick: the per-browser choice, its catalog fallback, the
//! picker projection and the create-request binding it contributes.
use super::super::contract::CreateOptions;
use crate::models::{ModelEntry, ModelsState, TierModelsState, TierName};
use saturn_app_client::surfaces::conversation::{
    ModelPickerDisplay, ModelPickerGroup, ModelPickerIntent, ModelPickerRow,
};
use saturn_app_client::surfaces::settings::providers::ladder::{effort_label, EFFORTS};
use serde::{Deserialize, Serialize};

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const KEY: &str = "saturn_new_chat_pick_v1";
const TIERS: [(TierName, &str); 3] = [
    (TierName::Cheap, "Fast"),
    (TierName::Normal, "Normal"),
    (TierName::Powerful, "Powerful"),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub(in crate::production) enum Binding {
    Tier(TierName),
    Model(String),
}

impl Default for Binding {
    fn default() -> Self {
        Self::Tier(TierName::Normal)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::production) struct Pick {
    pub binding: Binding,
    /// `None` inherits the tier or model default.
    #[serde(default)]
    pub effort: Option<String>,
}

impl Pick {
    pub fn load() -> Self {
        #[cfg(target_arch = "wasm32")]
        return crate::helpers::storage::get_json(KEY).unwrap_or_default();
        #[cfg(not(target_arch = "wasm32"))]
        Self::default()
    }
    pub fn persist(&self) {
        #[cfg(target_arch = "wasm32")]
        crate::helpers::storage::set_json(KEY, self);
    }
}

pub(in crate::production) fn tier_name(value: &str) -> Option<TierName> {
    TIERS
        .iter()
        .map(|(tier, _)| *tier)
        .find(|tier| tier.as_str() == value)
}

fn tier_title(tier: TierName) -> &'static str {
    TIERS
        .iter()
        .find(|(candidate, _)| *candidate == tier)
        .map_or("Normal", |(_, title)| title)
}

pub(in crate::production) fn tier_model(tiers: &TierModelsState, tier: TierName) -> &str {
    match tier {
        TierName::Cheap => &tiers.tiers.cheap,
        TierName::Normal => &tiers.tiers.normal,
        TierName::Powerful => &tiers.tiers.powerful,
    }
}

fn tier_effort(tiers: &TierModelsState, tier: TierName) -> Option<&str> {
    let efforts = tiers.tiers.efforts.as_ref()?;
    match tier {
        TierName::Cheap => efforts.cheap.as_deref(),
        TierName::Normal => efforts.normal.as_deref(),
        TierName::Powerful => efforts.powerful.as_deref(),
    }
}

/// The approval scorer's key never backs a chat model.
fn chat_model(entry: &ModelEntry) -> bool {
    !entry.provider.eq_ignore_ascii_case("jev")
}

pub(in crate::production) fn entry<'a>(
    models: &'a ModelsState,
    id: &str,
) -> Option<&'a ModelEntry> {
    models
        .models
        .iter()
        .find(|entry| entry.id == id && chat_model(entry))
}

fn model_id<'a>(binding: &'a Binding, tiers: &'a TierModelsState) -> &'a str {
    match binding {
        Binding::Tier(tier) => tier_model(tiers, *tier),
        Binding::Model(id) => id,
    }
}

/// Supported effort levels; `None` when unknown or not adjustable.
fn levels(binding: &Binding, models: &ModelsState, tiers: &TierModelsState) -> Option<Vec<String>> {
    entry(models, model_id(binding, tiers)).map(ModelEntry::effort_levels)
}

/// The pick to use now: a vanished model reverts to the default and an
/// effort the model cannot take reverts to its default.
pub(super) fn effective(pick: &Pick, models: &ModelsState, tiers: &TierModelsState) -> Pick {
    let mut pick = pick.clone();
    if let Binding::Model(id) = &pick.binding {
        if models.loaded && !entry(models, id).is_some_and(|entry| entry.dispatchable) {
            return Pick::default();
        }
    }
    let known = models.loaded && (tiers.loaded || matches!(pick.binding, Binding::Model(_)));
    if let Some(effort) = pick.effort.clone() {
        let canonical = EFFORTS.iter().any(|(id, _)| *id == effort);
        let supported =
            levels(&pick.binding, models, tiers).is_some_and(|levels| levels.contains(&effort));
        if !canonical || (known && !supported) {
            pick.effort = None;
        }
    }
    pick
}

pub(super) fn choose(
    pick: &Pick,
    intent: ModelPickerIntent,
    models: &ModelsState,
    tiers: &TierModelsState,
) -> Pick {
    let mut next = pick.clone();
    match intent {
        ModelPickerIntent::Tier(value) => match tier_name(&value) {
            Some(tier) => next.binding = Binding::Tier(tier),
            None => return pick.clone(),
        },
        ModelPickerIntent::Model(id) => next.binding = Binding::Model(id),
        ModelPickerIntent::Effort(value) => next.effort = (!value.is_empty()).then_some(value),
    }
    effective(&next, models, tiers)
}

pub(in crate::production) fn display(
    id: &str,
    pick: &Pick,
    models: &ModelsState,
    tiers: &TierModelsState,
    disabled: bool,
) -> ModelPickerDisplay {
    display_with_entry(
        id,
        pick,
        models,
        tiers,
        disabled,
        entry(models, model_id(&pick.binding, tiers)),
    )
}

pub(in crate::production) fn display_with_entry(
    id: &str,
    pick: &Pick,
    models: &ModelsState,
    tiers: &TierModelsState,
    disabled: bool,
    chosen: Option<&ModelEntry>,
) -> ModelPickerDisplay {
    let label = match &pick.binding {
        Binding::Tier(tier) => match tier_model(tiers, *tier) {
            "" => tier_title(*tier).to_string(),
            model => format!("{} · {model}", tier_title(*tier)),
        },
        Binding::Model(id) => chosen.map_or_else(|| id.clone(), ModelEntry::picker_label),
    };
    let tier_rows = TIERS
        .iter()
        .map(|(tier, title)| ModelPickerRow {
            value: tier.as_str().into(),
            title: (*title).into(),
            detail: Some(match tier_model(tiers, *tier) {
                "" if !tiers.loaded => "Loading…".into(),
                "" => "Not configured".into(),
                model => model.into(),
            }),
            selected: pick.binding == Binding::Tier(*tier),
        })
        .collect();
    let levels = chosen.map(ModelEntry::effort_levels).unwrap_or_default();
    let mut efforts: Vec<ModelPickerRow> = EFFORTS
        .iter()
        .filter(|(id, _)| levels.iter().any(|level| level == id))
        .map(|(id, label)| ModelPickerRow {
            value: (*id).into(),
            title: (*label).into(),
            detail: None,
            selected: pick.effort.as_deref() == Some(*id),
        })
        .collect();
    if !efforts.is_empty() {
        efforts.push(ModelPickerRow {
            value: String::new(),
            title: "Default".into(),
            detail: None,
            selected: pick.effort.is_none(),
        });
    }
    let effort = (!efforts.is_empty()).then(|| match (&pick.effort, &pick.binding) {
        (Some(effort), _) => effort_label(effort).to_string(),
        (None, Binding::Tier(tier)) => tier_effort(tiers, *tier)
            .filter(|effort| levels.iter().any(|level| level == effort))
            .map_or_else(|| "Default".into(), |effort| effort_label(effort).into()),
        (None, Binding::Model(_)) => "Default".into(),
    });
    let mut groups = Vec::new();
    for (name, choices) in models.dispatchable_grouped() {
        let rows: Vec<_> = choices
            .into_iter()
            .filter(|(id, _)| entry(models, id).is_some())
            .map(|(id, title)| ModelPickerRow {
                selected: pick.binding == Binding::Model(id.clone()),
                value: id,
                title,
                detail: None,
            })
            .collect();
        if !rows.is_empty() {
            groups.push(ModelPickerGroup { name, models: rows });
        }
    }
    ModelPickerDisplay {
        id: id.into(),
        label,
        effort,
        tiers: tier_rows,
        efforts,
        groups,
        disabled,
    }
}

/// Fills an unset binding from the pick; explicit overrides win wholesale.
pub(super) fn apply(mut options: CreateOptions, pick: &Pick) -> CreateOptions {
    if options.model.is_some() || options.model_tier.is_some() {
        return options;
    }
    match &pick.binding {
        Binding::Tier(tier) => options.model_tier = Some(tier.as_str().into()),
        Binding::Model(id) => options.model = Some(id.clone()),
    }
    if options.reasoning_effort.is_none() {
        options.reasoning_effort = pick.effort.clone();
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{TierEfforts, TierModels};

    fn model(id: &str, provider: &str, group: &str, efforts: Option<&[&str]>) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            genai_name: id.into(),
            provider: provider.into(),
            label: id.into(),
            group: group.into(),
            provider_id: None,
            dispatchable: true,
            supports_images: true,
            max_input_tokens: None,
            max_output_tokens: None,
            reasoning_efforts: efforts.map(|e| e.iter().map(|s| s.to_string()).collect()),
            input_modalities: None,
        }
    }

    fn catalog() -> ModelsState {
        let mut offline = model("offline-model", "openai", "OpenAI", Some(&[]));
        offline.dispatchable = false;
        ModelsState {
            models: vec![
                model(
                    "gemini-4-neon",
                    "gemini",
                    "Google",
                    Some(&["low", "medium", "high"]),
                ),
                model("flash-lite", "gemini", "Google", Some(&[])),
                model(
                    "opus-9",
                    "anthropic",
                    "Anthropic",
                    Some(&["low", "high", "max"]),
                ),
                model("jev-latest", "jev", "Jev", None),
                offline,
            ],
            loaded: true,
        }
    }

    fn tiers() -> TierModelsState {
        TierModelsState {
            tiers: TierModels {
                cheap: "flash-lite".into(),
                normal: "gemini-4-neon".into(),
                powerful: "opus-9".into(),
                efforts: Some(TierEfforts {
                    cheap: None,
                    normal: Some("medium".into()),
                    powerful: Some("high".into()),
                }),
            },
            loaded: true,
            ..Default::default()
        }
    }

    fn pick(binding: Binding, effort: Option<&str>) -> Pick {
        Pick {
            binding,
            effort: effort.map(String::from),
        }
    }

    #[test]
    fn default_is_normal_tier_with_inherited_effort_and_tiers_show_resolved_models() {
        let view = display("p", &Pick::default(), &catalog(), &tiers(), false);
        assert_eq!(view.label, "Normal · gemini-4-neon");
        assert_eq!(view.effort.as_deref(), Some("Medium"));
        let rows: Vec<_> = view
            .tiers
            .iter()
            .map(|row| (row.title.as_str(), row.detail.as_deref(), row.selected))
            .collect();
        assert_eq!(
            rows,
            [
                ("Fast", Some("flash-lite"), false),
                ("Normal", Some("gemini-4-neon"), true),
                ("Powerful", Some("opus-9"), false),
            ]
        );
    }

    #[test]
    fn effort_menu_lists_only_supported_levels_and_hides_for_fixed_effort_models() {
        let view = display("p", &Pick::default(), &catalog(), &tiers(), false);
        let efforts: Vec<_> = view.efforts.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(efforts, ["Low", "Medium", "High", "Default"]);
        assert!(view.efforts.last().unwrap().selected);
        let fast = pick(Binding::Tier(TierName::Cheap), None);
        let view = display("p", &fast, &catalog(), &tiers(), false);
        assert!(view.efforts.is_empty());
        assert_eq!(view.effort, None);
        let unknown = pick(Binding::Model("operator-alias".into()), None);
        assert!(
            display("p", &unknown, &ModelsState::default(), &tiers(), false)
                .efforts
                .is_empty()
        );
    }

    #[test]
    fn switching_to_a_model_without_the_effort_drops_it_to_default() {
        let chosen = choose(
            &Pick::default(),
            ModelPickerIntent::Effort("medium".into()),
            &catalog(),
            &tiers(),
        );
        assert_eq!(chosen.effort.as_deref(), Some("medium"));
        let powerful = choose(
            &chosen,
            ModelPickerIntent::Tier("powerful".into()),
            &catalog(),
            &tiers(),
        );
        assert_eq!(powerful, pick(Binding::Tier(TierName::Powerful), None));
        let high = choose(
            &powerful,
            ModelPickerIntent::Effort("high".into()),
            &catalog(),
            &tiers(),
        );
        let view = display("p", &high, &catalog(), &tiers(), false);
        assert_eq!(view.effort.as_deref(), Some("High"));
        let model = choose(
            &high,
            ModelPickerIntent::Model("gemini-4-neon".into()),
            &catalog(),
            &tiers(),
        );
        assert_eq!(
            model,
            pick(Binding::Model("gemini-4-neon".into()), Some("high"))
        );
        let bogus = choose(
            &Pick::default(),
            ModelPickerIntent::Tier("jev".into()),
            &catalog(),
            &tiers(),
        );
        assert_eq!(bogus, Pick::default());
    }

    #[test]
    fn more_models_groups_dispatchable_models_by_provider_without_jev() {
        let chosen = pick(Binding::Model("opus-9".into()), None);
        let view = display("p", &chosen, &catalog(), &tiers(), false);
        let groups: Vec<_> = view
            .groups
            .iter()
            .map(|group| {
                (
                    group.name.as_str(),
                    group
                        .models
                        .iter()
                        .map(|row| (row.value.as_str(), row.selected))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                (
                    "Google",
                    vec![("gemini-4-neon", false), ("flash-lite", false)]
                ),
                ("Anthropic", vec![("opus-9", true)]),
            ]
        );
        assert_eq!(view.label, "opus-9");
        assert!(view.tiers.iter().all(|row| !row.selected));
    }

    #[test]
    fn remembered_pick_falls_back_when_its_model_vanished_or_storage_is_corrupt() {
        for gone in ["deleted-model", "offline-model", "jev-latest"] {
            let remembered = pick(Binding::Model(gone.into()), Some("high"));
            assert_eq!(
                effective(&remembered, &catalog(), &tiers()),
                Pick::default()
            );
        }
        let unloaded = pick(Binding::Model("deleted-model".into()), None);
        assert_eq!(
            effective(&unloaded, &ModelsState::default(), &tiers()),
            unloaded
        );
        let garbage = pick(Binding::Tier(TierName::Normal), Some("ludicrous"));
        assert_eq!(effective(&garbage, &catalog(), &tiers()).effort, None);
        let stored =
            serde_json::to_string(&pick(Binding::Model("opus-9".into()), Some("max"))).unwrap();
        assert_eq!(
            stored,
            r#"{"binding":{"kind":"model","value":"opus-9"},"effort":"max"}"#
        );
        assert!(
            serde_json::from_str::<Pick>(r#"{"binding":{"kind":"tier","value":"jev"}}"#).is_err()
        );
    }

    #[test]
    fn spawn_options_bind_the_tier_symbolically_or_pin_the_model_with_effort() {
        let tier = apply(
            CreateOptions::default(),
            &pick(Binding::Tier(TierName::Powerful), Some("high")),
        );
        assert_eq!(tier.model_tier.as_deref(), Some("powerful"));
        assert_eq!(tier.model, None);
        assert_eq!(tier.reasoning_effort.as_deref(), Some("high"));
        let model = apply(
            CreateOptions::default(),
            &pick(Binding::Model("opus-9".into()), None),
        );
        assert_eq!(model.model.as_deref(), Some("opus-9"));
        assert_eq!(model.model_tier, None);
        assert_eq!(model.reasoning_effort, None);
        let overridden = CreateOptions {
            model: Some("dialog-pin".into()),
            ..Default::default()
        };
        let kept = apply(
            overridden.clone(),
            &pick(Binding::Tier(TierName::Cheap), Some("low")),
        );
        assert_eq!(kept, overridden);
        let body = crate::net::api::create_agent_body(
            "Agent 1",
            None,
            tier.model.as_deref(),
            tier.model_tier.as_deref(),
            tier.reasoning_effort.as_deref(),
        );
        assert_eq!(
            body,
            serde_json::json!({"title": "Agent 1", "model_tier": "powerful", "reasoning_effort": "high"})
        );
    }
}
