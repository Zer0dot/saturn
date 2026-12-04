use super::*;

fn item(id: &str, saved: bool) -> CatalogItem {
    CatalogItem {
        id: id.into(),
        label: id.into(),
        saved,
        listed: true,
        ..Default::default()
    }
}

fn catalog() -> Vec<CatalogItem> {
    vec![
        item("zeta/one", true),
        item("alpha/two", true),
        CatalogItem {
            retired: true,
            listed: false,
            ..item("gone/old", true)
        },
        CatalogItem {
            manual: true,
            listed: false,
            ..item("mine/custom", true)
        },
        item("qwen/coder", false),
        CatalogItem {
            new: true,
            ..item("google/gemini-pro", false)
        },
        item("anthropic/sonnet", false),
    ]
}

fn view(items: &[CatalogItem], draft: &ChecklistDraft, ui: &ChecklistUi) -> ChecklistView {
    project_checklist(
        items,
        draft,
        ui,
        ChecklistContext {
            row: "custom:p".into(),
            can_discover: true,
            can_add: true,
            discovered_at: Some(1_000),
            now: 1_000 + 2 * 86_400,
            ..Default::default()
        },
    )
}

fn ids(rows: &[ChecklistRow]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

fn open() -> ChecklistUi {
    ChecklistUi {
        open: true,
        ..Default::default()
    }
}

#[test]
fn saved_models_group_alphabetically_and_rows_stay_put_until_save() {
    let items = catalog();
    let mut draft = ChecklistDraft::default();
    let before = view(&items, &draft, &open());
    assert_eq!(
        ids(&before.enabled),
        ["alpha/two", "gone/old", "mine/custom", "zeta/one"]
    );
    assert_eq!(before.other_total, 3);
    assert_eq!(before.discovery, "Discovered 5 models · 2 days ago");
    draft.set_checked(&items, "zeta/one", false);
    draft.set_checked(&items, "qwen/coder", true);
    let after = view(&items, &draft, &open());
    assert_eq!(ids(&after.enabled), ids(&before.enabled));
    assert_eq!(ids(&after.other), ids(&before.other));
    let zeta = after.enabled.iter().find(|r| r.id == "zeta/one").unwrap();
    assert!(!zeta.checked && zeta.changed);
    let qwen = after.other.iter().find(|r| r.id == "qwen/coder").unwrap();
    assert!(qwen.checked && qwen.changed);
    assert_eq!((after.added, after.removed), (1, 1));
    draft.set_checked(&items, "zeta/one", true);
    draft.set_checked(&items, "qwen/coder", false);
    assert!(draft.is_empty(), "re-toggling returns to the saved state");
}

#[test]
fn tags_mark_new_retired_manual_and_labels_only_when_different() {
    let mut items = catalog();
    items[0].label = "Zeta One".into();
    let mut draft = ChecklistDraft::default();
    assert!(draft.add_manual(&items, " staged/model "));
    let v = view(&items, &draft, &open());
    let tag = |rows: &[ChecklistRow], id: &str| rows.iter().find(|r| r.id == id).unwrap().tag;
    assert_eq!(tag(&v.enabled, "gone/old"), Some(ModelTag::Retired));
    assert_eq!(tag(&v.enabled, "mine/custom"), Some(ModelTag::Manual));
    assert_eq!(tag(&v.other, "google/gemini-pro"), Some(ModelTag::New));
    assert_eq!(tag(&v.other, "qwen/coder"), None);
    assert_eq!(tag(&v.staged, "staged/model"), Some(ModelTag::Manual));
    let zeta = v.enabled.iter().find(|r| r.id == "zeta/one").unwrap();
    assert_eq!(zeta.label.as_deref(), Some("Zeta One"));
    assert!(v
        .enabled
        .iter()
        .find(|r| r.id == "alpha/two")
        .unwrap()
        .label
        .is_none());
}

#[test]
fn search_filters_only_other_counts_matches_and_highlights() {
    let items = catalog();
    let ui = ChecklistUi {
        query: "GOO".into(),
        ..open()
    };
    let v = view(&items, &ChecklistDraft::default(), &ui);
    assert_eq!(v.enabled.len(), 4, "search never filters Enabled");
    assert_eq!(ids(&v.other), ["google/gemini-pro"]);
    assert_eq!((v.other_matches, v.other_total), (1, 3));
    assert_eq!(v.other[0].highlight, Some((0, 3)));
    let none = view(
        &items,
        &ChecklistDraft::default(),
        &ChecklistUi {
            query: "nothing".into(),
            ..open()
        },
    );
    assert!(none.other.is_empty());
    assert_eq!(none.other_matches, 0);
}

#[test]
fn three_sorts_order_other() {
    let items = catalog();
    let sorted = |sort| {
        ids(&view(
            &items,
            &ChecklistDraft::default(),
            &ChecklistUi { sort, ..open() },
        )
        .other)
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>()
    };
    assert_eq!(
        sorted(ChecklistSort::Default),
        ["google/gemini-pro", "qwen/coder", "anthropic/sonnet"],
        "new first, then discovery order"
    );
    assert_eq!(
        sorted(ChecklistSort::Asc),
        ["anthropic/sonnet", "google/gemini-pro", "qwen/coder"]
    );
    assert_eq!(
        sorted(ChecklistSort::Desc),
        ["qwen/coder", "google/gemini-pro", "anthropic/sonnet"]
    );
    assert_eq!(ChecklistSort::parse("desc"), ChecklistSort::Desc);
    assert_eq!(ChecklistSort::parse("bogus"), ChecklistSort::Default);
}

#[test]
fn check_all_shown_checks_only_current_matches() {
    let items = catalog();
    let ui = ChecklistUi {
        query: "en/".into(),
        ..open()
    };
    let mut draft = ChecklistDraft::default();
    for id in shown_ids(&items, &ui) {
        draft.set_checked(&items, &id, true);
    }
    let (add, remove) = draft.payload(&items);
    assert_eq!(add, ["qwen/coder"]);
    assert!(remove.is_empty());
}

#[test]
fn payload_uncheck_all_manual_and_revert() {
    let items = catalog();
    let mut draft = ChecklistDraft::default();
    assert!(draft.add_manual(&items, "extra/one"));
    assert!(
        !draft.add_manual(&items, "extra/one"),
        "no duplicate staging"
    );
    assert!(!draft.add_manual(&items, "bad::id"));
    assert!(
        draft.add_manual(&items, "qwen/coder"),
        "a known id is checked"
    );
    assert_eq!(draft.manual, ["extra/one"]);
    draft.set_checked(&items, "alpha/two", false);
    assert_eq!(
        draft.payload(&items),
        (
            vec!["qwen/coder".to_string(), "extra/one".to_string()],
            vec!["alpha/two".to_string()]
        )
    );
    draft.set_checked(&items, "extra/one", false);
    assert!(draft.manual.is_empty(), "unchecking a staged id drops it");
    draft.uncheck_saved(&items);
    let (_, remove) = draft.payload(&items);
    assert_eq!(remove, ["zeta/one", "alpha/two", "gone/old", "mine/custom"]);
    let reverted = view(&items, &ChecklistDraft::default(), &open());
    assert_eq!((reverted.added, reverted.removed), (0, 0));
    assert!(reverted
        .enabled
        .iter()
        .all(|row| row.checked && !row.changed));
}

#[test]
fn thousands_of_models_project_quickly_and_render_capped() {
    let items: Vec<CatalogItem> = (0..5_000)
        .map(|n| item(&format!("vendor{}/model-{n}", n % 40), n % 97 == 0))
        .collect();
    let mut draft = ChecklistDraft::default();
    for id in shown_ids(&items, &open()) {
        draft.set_checked(&items, &id, true);
    }
    let started = std::time::Instant::now();
    let mut query = String::new();
    for ch in "vendor3/model-12".chars() {
        query.push(ch);
        let v = view(
            &items,
            &draft,
            &ChecklistUi {
                query: query.clone(),
                ..open()
            },
        );
        assert!(v.other.len() <= OTHER_RENDER_CAP);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "per-keystroke projection too slow: {:?}",
        started.elapsed()
    );
    let all = view(&items, &draft, &open());
    assert_eq!(all.other.len(), OTHER_RENDER_CAP);
    assert!(all.other_matches > OTHER_RENDER_CAP);
    let closed = view(&items, &draft, &ChecklistUi::default());
    assert!(closed.other.is_empty(), "closed Other renders no rows");
}

#[test]
fn relative_time_and_rerun_note() {
    assert_eq!(relative_time(100, 90), "just now");
    assert_eq!(relative_time(3_600, 0), "1 hour ago");
    assert_eq!(relative_time(2 * 86_400, 0), "2 days ago");
    assert_eq!(relative_time(0, 50), "just now");
    let items = catalog();
    assert_eq!(
        rerun_note(&items, true),
        "1 new, 1 enabled no longer listed"
    );
    assert_eq!(
        rerun_note(&items, false),
        "0 new, 1 enabled no longer listed"
    );
}

fn render(view: ChecklistView) -> String {
    let mut dom = VirtualDom::new_with_props(
        |view: ChecklistView| rsx! { ModelChecklist { view, on_intent: |_| {} } },
        view,
    );
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

#[test]
fn renders_empty_enabled_no_matches_and_collapsed_other() {
    let items = vec![item("a/one", false)];
    let closed = render(view(
        &items,
        &ChecklistDraft::default(),
        &ChecklistUi::default(),
    ));
    assert!(closed.contains("No models enabled yet. Open Other to pick some."));
    assert!(closed.contains("Other · 1"));
    assert!(!closed.contains("a/one"), "collapsed Other renders no rows");
    assert!(!closed.contains("open=true"));
    let empty_search = render(view(
        &items,
        &ChecklistDraft::default(),
        &ChecklistUi {
            query: "zzz".into(),
            ..open()
        },
    ));
    assert!(empty_search.contains("No models match."));
    assert!(empty_search.contains("0 of 1 match"));
    assert!(empty_search.contains("open=true"));
}

#[test]
fn save_bar_is_always_reserved_and_activates_with_changes() {
    let items = catalog();
    let clean = render(view(&items, &ChecklistDraft::default(), &open()));
    assert!(clean.contains("provider-models-bar\" data-active=\"false\""));
    let mut draft = ChecklistDraft::default();
    draft.set_checked(&items, "qwen/coder", true);
    draft.set_checked(&items, "alpha/two", false);
    draft.set_checked(&items, "zeta/one", false);
    let dirty = render(view(&items, &draft, &open()));
    assert!(dirty.contains("provider-models-bar\" data-active=\"true\""));
    assert!(dirty.contains("+1 −2"));
    assert!(dirty.contains(" unsaved"));
    let mut saving = view(&items, &draft, &open());
    saving.status.pending = true;
    saving.saving = true;
    let saving = render(saving);
    assert!(saving.contains("Saving…"));
}

#[test]
fn rediscovering_keeps_the_button_and_line_in_place() {
    let items = catalog();
    let mut v = view(&items, &ChecklistDraft::default(), &open());
    v.rediscovering = true;
    v.discovery = "Discovering models…".into();
    let html = render(v);
    assert!(html.contains("Rediscover models"));
    assert!(html.contains("aria-busy=\"true\""));
    assert!(html.contains("Discovering models…"));
    let mut noted = view(&items, &ChecklistDraft::default(), &open());
    noted.note = Some("2 new, 1 enabled no longer listed".into());
    assert!(render(noted).contains("2 new, 1 enabled no longer listed"));
}

#[test]
fn reconcile_keeps_the_chosen_state_against_a_fresher_catalog() {
    let seen = catalog();
    let mut draft = ChecklistDraft::default();
    draft.set_checked(&seen, "qwen/coder", true);
    draft.set_checked(&seen, "anthropic/sonnet", true);
    draft.set_checked(&seen, "alpha/two", false);
    draft.set_checked(&seen, "zeta/one", false);
    draft.add_manual(&seen, "extra/one");
    let mut fresh = seen.clone();
    for item in &mut fresh {
        match item.id.as_str() {
            "anthropic/sonnet" => item.saved = true,
            "zeta/one" => item.saved = false,
            _ => {}
        }
    }
    assert_eq!(
        draft.reconcile(&seen, &fresh),
        (
            vec!["qwen/coder".to_string(), "extra/one".to_string()],
            vec!["alpha/two".to_string()]
        )
    );
}

thread_local! {
    static SCROLL_UI: std::cell::Cell<Option<Signal<ChecklistUi>>> = const { std::cell::Cell::new(None) };
}

fn scroll_root() -> Element {
    let ui = use_signal(open);
    SCROLL_UI.with(|cell| cell.set(Some(ui)));
    let items = vec![item("a/one", false), item("b/two", false)];
    let view = view(&items, &ChecklistDraft::default(), &ui.read());
    rsx! { ModelChecklist { view, on_intent: |_| {} } }
}

fn remounts_rows(dom: &mut VirtualDom, edit: impl FnOnce(&mut ChecklistUi)) -> bool {
    let mut ui = SCROLL_UI.with(|cell| cell.get()).unwrap();
    dom.in_runtime(|| edit(&mut ui.write()));
    let edits = dom.render_immediate_to_vec().edits;
    edits.iter().any(|edit| {
        matches!(
            edit,
            dioxus::core::Mutation::ReplaceWith { .. } | dioxus::core::Mutation::Remove { .. }
        )
    })
}

#[test]
fn other_scroller_remounts_at_the_top_when_query_or_sort_changes() {
    let mut dom = VirtualDom::new(scroll_root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("data-scroll-key=\"default|\""));
    assert!(
        remounts_rows(&mut dom, |ui| ui.sort = ChecklistSort::Asc),
        "same rows, new sort: the scroller must remount"
    );
    assert!(
        remounts_rows(&mut dom, |ui| ui.query = "o".into()),
        "a query keeps both rows yet must remount the scroller"
    );
    assert!(
        !remounts_rows(&mut dom, |ui| ui.manual_input = "x".into()),
        "unrelated edits keep the scroller and its scroll position"
    );
    assert_eq!(other_scroll_key(" o ", ChecklistSort::Asc), "asc|o");
}

fn css_rule<'a>(css: &'a str, selector: &str) -> &'a str {
    let start = css.find(&format!("{selector}{{")).expect(selector) + selector.len() + 1;
    &css[start..start + css[start..].find('}').unwrap()]
}

#[test]
fn checklist_css_keeps_the_layout_from_shifting() {
    let css = include_str!("../../../../../assets/ui-providers.css");
    assert!(css_rule(css, ".provider-models-rows").contains("overflow-anchor:none"));
    let closed = css_rule(css, ".provider-models-other>summary");
    let open = css_rule(css, ".provider-models-other[open]>summary");
    assert!(
        closed.contains("border-bottom:1px solid transparent"),
        "{closed}"
    );
    assert!(open.contains("border-bottom:1px solid"), "{open}");
    let search = css_rule(css, ".provider-models-tools input");
    assert!(search.contains("min-height:31px") && search.contains("box-sizing:border-box"));
}

fn inputs(switches: [(bool, Option<bool>); 3]) -> ModelInputs {
    ModelInputs {
        model: "openai::subq-savant-1.4".into(),
        switches: switches.map(|(enabled, forced)| ModalitySwitch {
            enabled,
            forced,
            discovered: false,
            unsupported: false,
        }),
    }
}

#[test]
fn input_switch_forces_the_opposite_then_returns_to_automatic() {
    let auto_off = inputs([(false, None), (true, None), (false, Some(false))]);
    assert_eq!(auto_off.toggled(0), [Some(true), None, Some(false)]);
    assert_eq!(auto_off.toggled(1), [None, Some(false), Some(false)]);
    assert_eq!(auto_off.toggled(2), [None, None, None]);
    assert_eq!(auto_off.toggled(9), [None, None, Some(false)]);
    assert!(switch_title("Image", auto_off.switches[0]).contains("force on"));
    assert!(switch_title("Audio", auto_off.switches[2]).contains("your override"));
}

#[test]
fn only_enabled_rows_carry_input_switches() {
    let mut items = catalog();
    for item in &mut items {
        item.inputs = Some(inputs([(true, None); 3]));
    }
    let ui = ChecklistUi {
        open: true,
        ..Default::default()
    };
    let view = project_checklist(&items, &ChecklistDraft::default(), &ui, Default::default());
    assert!(!view.enabled.is_empty());
    assert!(view.enabled.iter().all(|row| row.inputs.is_some()));
    assert!(!view.other.is_empty());
    assert!(view.other.iter().all(|row| row.inputs.is_none()));
}

#[test]
fn switch_names_its_origin_and_state_without_colour() {
    let switch = |enabled, forced, discovered| ModalitySwitch {
        enabled,
        forced,
        discovered,
        unsupported: false,
    };
    let reported = switch_title("Image", switch(true, None, true));
    assert!(reported.contains("Image input on"), "{reported}");
    assert!(reported.contains("reported by the provider"), "{reported}");
    assert!(reported.contains("force off"), "{reported}");
    let table = switch_title("PDF", switch(false, None, false));
    assert!(table.contains("built-in table"), "{table}");
    let forced = switch_title("Audio", switch(true, Some(true), false));
    assert!(forced.contains("your override"), "{forced}");
    assert!(forced.contains("Click for automatic"), "{forced}");
    assert_eq!(switch_mark(switch(true, None, true)), "✓");
    assert_eq!(switch_mark(switch(false, None, false)), "✕");
    assert_eq!(switch_mark(switch(false, Some(false), false)), "✕*");
}
