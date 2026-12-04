//! Gallery fixture: a custom provider with a large discovered catalog,
//! driven locally so staging, search, sort and save run without a backend.
use super::checklist::*;
use super::*;

/// Size of the fixture catalog; large enough to exercise the render cap.
pub const PREVIEW_CATALOG: usize = 1_500;

const VENDORS: [&str; 12] = [
    "openai",
    "anthropic",
    "google",
    "meta-llama",
    "mistralai",
    "qwen",
    "deepseek",
    "cohere",
    "nousresearch",
    "microsoft",
    "x-ai",
    "z-ai",
];
const KINDS: [&str; 8] = [
    "chat", "instruct", "flash", "pro", "mini", "coder", "vision", "max",
];

/// Deterministic fixture catalog: a few enabled, the rest discovered.
/// What the fixture's provider reports for its one model with input switches.
const AUTO_INPUTS: [bool; 3] = [true, false, false];

pub fn preview_catalog(size: usize) -> Vec<CatalogItem> {
    let mut items: Vec<CatalogItem> = (0..size)
        .map(|n| {
            let vendor = VENDORS[n % VENDORS.len()];
            let kind = KINDS[(n / VENDORS.len()) % KINDS.len()];
            let id = format!("{vendor}/{vendor}-{}.{}-{kind}", 1 + n % 7, n / 96);
            CatalogItem {
                saved: n % 250 == 0,
                listed: true,
                new: n % 311 == 7,
                label: id.clone(),
                id,
                ..Default::default()
            }
        })
        .collect();
    items.push(CatalogItem {
        id: "sakana/fugu-max".into(),
        label: "Fugu Max".into(),
        saved: true,
        retired: true,
        inputs: Some(ModelInputs {
            model: "openai::sakana/fugu-max".into(),
            switches: [
                ModalitySwitch {
                    enabled: true,
                    forced: None,
                    discovered: true,
                    unsupported: false,
                },
                ModalitySwitch {
                    enabled: false,
                    forced: Some(false),
                    discovered: false,
                    unsupported: false,
                },
                ModalitySwitch {
                    enabled: false,
                    forced: None,
                    discovered: true,
                    unsupported: false,
                },
            ],
        }),
        ..Default::default()
    });
    items.push(CatalogItem {
        id: "mine/finetune-7".into(),
        label: "mine/finetune-7".into(),
        saved: true,
        manual: true,
        ..Default::default()
    });
    items
}

#[derive(Clone, PartialEq)]
struct Fixture {
    items: Vec<CatalogItem>,
    draft: ChecklistDraft,
    ui: ChecklistUi,
    discovered_at: i64,
}

fn apply(fixture: &mut Fixture, intent: ProviderIntent) {
    use ProviderIntent::*;
    let items = fixture.items.clone();
    match intent {
        ModelChecked(_, id, checked) => fixture.draft.set_checked(&items, &id, checked),
        ModelInputs(_, model, value) => {
            for inputs in fixture.items.iter_mut().filter_map(|i| i.inputs.as_mut()) {
                if inputs.model != model {
                    continue;
                }
                for ((switch, forced), auto) in
                    inputs.switches.iter_mut().zip(value).zip(AUTO_INPUTS)
                {
                    switch.enabled = forced.unwrap_or(auto);
                    switch.forced = forced;
                }
            }
        }
        UncheckAll(_) => fixture.draft.uncheck_saved(&items),
        CheckAllShown(_) => {
            for id in shown_ids(&items, &fixture.ui) {
                fixture.draft.set_checked(&items, &id, true);
            }
        }
        OtherQuery(_, query) => fixture.ui.query = query,
        OtherSort(_, sort) => fixture.ui.sort = ChecklistSort::parse(&sort),
        OtherOpen(_, open) => fixture.ui.open = open,
        ManualModel(_, value) => fixture.ui.manual_input = value,
        AddManual(_) => {
            if fixture.draft.add_manual(&items, &fixture.ui.manual_input) {
                fixture.ui.manual_input.clear();
            }
        }
        Discard(_) => fixture.draft = ChecklistDraft::default(),
        SaveModels(_) => {
            let (add, remove) = fixture.draft.payload(&items);
            for item in &mut fixture.items {
                if add.contains(&item.id) {
                    item.saved = true;
                    item.new = false;
                } else if remove.contains(&item.id) {
                    item.saved = false;
                }
            }
            for id in fixture.draft.manual.drain(..) {
                fixture.items.push(CatalogItem {
                    label: id.clone(),
                    id,
                    saved: true,
                    manual: true,
                    ..Default::default()
                });
            }
            fixture.draft = ChecklistDraft::default();
        }
        Rediscover(_) => {
            for item in &mut fixture.items {
                item.new = false;
            }
            for id in ["google/gemini-4.1-pro", "qwen/qwen4-coder"] {
                if !fixture.items.iter().any(|item| item.id == id) {
                    fixture.items.push(CatalogItem {
                        id: id.into(),
                        listed: true,
                        new: true,
                        ..Default::default()
                    });
                }
            }
            fixture.ui.note = Some(rerun_note(&fixture.items, true));
            fixture.discovered_at += 2 * 86_400;
        }
        _ => {}
    }
}

#[component]
pub fn ProviderModelsPreview() -> Element {
    let mut fixture = use_signal(|| Fixture {
        items: preview_catalog(PREVIEW_CATALOG),
        draft: ChecklistDraft::default(),
        ui: ChecklistUi::default(),
        discovered_at: 0,
    });
    let current = fixture.read().clone();
    let checklist = project_checklist(
        &current.items,
        &current.draft,
        &current.ui,
        ChecklistContext {
            row: "custom:fixture".into(),
            can_discover: true,
            can_add: true,
            discovered_at: Some(current.discovered_at),
            now: current.discovered_at + 2 * 86_400,
            ..Default::default()
        },
    );
    let data = ModelsProvidersData {
        loaded: true,
        selected: "custom:fixture".into(),
        custom: vec![CustomProviderRow {
            id: "fixture".into(),
            label: "OpenRouter (fixture)".into(),
            url: "https://provider.invalid/api/v1/".into(),
            protocol: "openai".into(),
            configured: true,
            model_count: current.items.iter().filter(|item| item.saved).count(),
            checklist,
            ..Default::default()
        }],
        ..Default::default()
    };
    rsx! {
        ModelsProvidersView { data, on_intent: move |intent| apply(&mut fixture.write(), intent) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_saves_regroup_and_rediscovery_marks_new() {
        let mut fixture = Fixture {
            items: preview_catalog(300),
            draft: ChecklistDraft::default(),
            ui: ChecklistUi::default(),
            discovered_at: 0,
        };
        let first_other = fixture
            .items
            .iter()
            .find(|item| !item.saved)
            .unwrap()
            .id
            .clone();
        let row = "custom:fixture".to_string();
        apply(
            &mut fixture,
            ProviderIntent::ModelChecked(row.clone(), first_other.clone(), true),
        );
        apply(&mut fixture, ProviderIntent::SaveModels(row.clone()));
        assert!(fixture
            .items
            .iter()
            .any(|item| item.id == first_other && item.saved));
        assert!(fixture.draft.is_empty());
        apply(&mut fixture, ProviderIntent::Rediscover(row));
        assert_eq!(
            fixture.ui.note.as_deref(),
            Some("2 new, 1 enabled no longer listed")
        );
    }

    #[test]
    fn fixture_returning_to_automatic_shows_the_reported_value() {
        let mut fixture = Fixture {
            items: preview_catalog(3),
            draft: ChecklistDraft::default(),
            ui: ChecklistUi::default(),
            discovered_at: 0,
        };
        let model = "openai::sakana/fugu-max".to_string();
        let switches = |fixture: &Fixture| {
            fixture
                .items
                .iter()
                .find_map(|i| i.inputs.clone())
                .unwrap()
                .switches
        };
        let row = "custom:fixture".to_string();
        let set = |fixture: &mut Fixture, value| {
            apply(
                fixture,
                ProviderIntent::ModelInputs(row.clone(), model.clone(), value),
            );
        };
        set(&mut fixture, [Some(true), Some(false), None]);
        set(&mut fixture, [Some(true), None, None]);
        assert!(!switches(&fixture)[1].enabled, "PDF back to reported off");
        set(&mut fixture, [None, None, None]);
        assert!(switches(&fixture)[0].enabled, "image back to reported on");
        assert!(switches(&fixture).iter().all(|s| s.forced.is_none()));
    }
}
