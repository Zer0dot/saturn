use super::view::fade_edges;
use super::*;
use dioxus::prelude::{Element, VirtualDom};

fn search(query: &str) -> Vec<ControlDestination> {
    search_controls(CONTROLS, &Category::ALL, query)
}

#[test]
fn settings_has_exact_confirmed_categories_and_controls_only_search() {
    assert_eq!(Category::ALL.len(), 13);
    assert_eq!(
        Category::ALL
            .iter()
            .filter(|category| category.personal())
            .count(),
        3
    );
    let ids: Vec<_> = CONTROLS.iter().map(|control| control.id).collect();
    assert_eq!(
        ids,
        [
            "files",
            "agent-management",
            "display-name",
            "identity",
            "bindings",
            "provider",
            "tier",
            "context",
            "guidance",
            "search",
            "github",
            "hosts",
            "tool-approval",
            "execution",
            "backup",
            "diagnostics",
            "scout-models",
            "scouts",
            "display",
            "streaming",
        ]
    );
    let keywords = |id| CONTROLS.iter().find(|c| c.id == id).unwrap().keywords;
    assert_eq!(keywords("context"), "tokens compaction limits");
    assert_eq!(keywords("tier"), "model effort default");
    assert_eq!(
        keywords("execution"),
        "pause resume concurrency cap pending"
    );
    assert_eq!(search("tokens")[0].category, Category::Models);
    assert_eq!(search("private-host")[0].id, "hosts");
    assert!(search("example skill").is_empty());
    assert!(search("   ").is_empty());
    assert!(search("EXA")
        .iter()
        .all(|result| result.category == Category::Connections));
    assert!(CONTROLS
        .iter()
        .all(|control| !matches!(control.category, Category::Integrations | Category::Skills)));
}

#[test]
fn staged_forms_compare_actual_saved_values() {
    let mut draft = FormDraft::new("saved");
    draft.edit("changed".into());
    assert!(draft.dirty());
    draft.state = crate::ui::EditorState::Conflict;
    draft.edit("saved".into());
    assert!(!draft.dirty());
    assert!(draft.state == crate::ui::EditorState::Ready);
}

#[test]
fn pending_form_cannot_reset_or_edit_its_submitted_values() {
    let mut draft = FormDraft::new("saved");
    draft.edit("submitted".into());
    draft.state = crate::ui::EditorState::Saving;
    draft.reset();
    draft.edit("replacement".into());
    assert_eq!(draft.text, "submitted");
    assert_eq!(draft.saved, "saved");
    assert!(draft.state.is_busy());
}

fn data(category: Category) -> SettingsData {
    let skill = InventoryItem {
        id: "example-skill".into(),
        name: "Example skill".into(),
        description: "A shared skill definition.".into(),
        kind: "Skill".into(),
        status: "Saved".into(),
        origin: "Canvas member".into(),
        agents: Vec::new(),
        details: vec![("Scope".into(), "Shared definition".into())],
        instructions: Some("Verify the result before handing off.".into()),
        files: vec![("reference.md".into(), "Supporting reference.".into())],
        editor: Some(crate::surfaces::EditorKind::Skill),
        modification_route: "Any Canvas member can open the shared skill editor.".into(),
    };
    let item = |name: &str| InventoryItem {
        id: name.to_lowercase().replace(' ', "-"),
        name: name.into(),
        editor: None,
        ..skill.clone()
    };
    SettingsData {
        open: true,
        category,
        load: LoadState::Ready,
        instructions: FormDraft::new("Keep updates concise."),
        inventories: [
            (Category::Skills, skill.clone()),
            (Category::Integrations, item("Example integration")),
        ]
        .into_iter()
        .map(|(category, item)| Inventory {
            category,
            state: LoadState::Ready,
            items: vec![item],
            ..Default::default()
        })
        .collect(),
        ..Default::default()
    }
}

fn render_with(data: SettingsData, categories: Vec<Category>) -> String {
    use dioxus::prelude::*;
    fn root(props: (SettingsData, Vec<Category>)) -> Element {
        let (data, categories) = props;
        rsx! { SettingsView { data, categories, controls: CONTROLS.to_vec(), on_intent: |_| {} } }
    }
    let mut dom = VirtualDom::new_with_props(root, (data, categories));
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn render(data: SettingsData) -> String {
    render_with(data, Category::ALL.to_vec())
}

fn render_inventory(data: SettingsData) -> String {
    use dioxus::prelude::*;
    fn root(data: SettingsData) -> Element {
        rsx! { InventoryView { data, on_intent: |_| {}, on_editor_request: |_| {} } }
    }
    let mut dom = VirtualDom::new_with_props(root, data);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

pub(super) fn render_root(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

/// The attributes of the first `<textarea>` on the page.
pub(super) fn textarea(page: &str) -> &str {
    page.split_once("<textarea")
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .0
}

fn skills_inventory(data: &mut SettingsData) -> &mut Inventory {
    data.inventories
        .iter_mut()
        .find(|i| i.category == Category::Skills)
        .unwrap()
}

#[test]
fn a_pending_save_locks_the_instructions_editor_and_an_edit_does_not() {
    fn button_attributes<'a>(html: &'a str, label: &str) -> &'a str {
        html.split_once(label)
            .unwrap()
            .0
            .rsplit_once("<button")
            .unwrap()
            .1
    }
    let mut pending = data(Category::Instructions);
    pending.instructions.edit("submitted guidance".into());
    pending.instructions.state = crate::ui::EditorState::Saving;
    let html = render(pending);
    assert!(button_attributes(&html, ">Reset</button>").contains("disabled"));
    assert!(textarea(&html).contains("disabled"));

    let mut edited = data(Category::Instructions);
    edited.instructions.edit("new draft".into());
    let html = render(edited);
    assert!(!html.contains("<fieldset"));
    assert!(!button_attributes(&html, ">Reset</button>").contains("disabled"));
    assert!(!button_attributes(&html, ">Apply</button>").contains("disabled"));
    assert!(!textarea(&html).contains("disabled"));
}

#[test]
fn every_category_renders_without_runtime_context() {
    for category in Category::ALL {
        let html = render(data(category));
        let heading = html
            .split_once("<h2>")
            .and_then(|(_, tail)| tail.split_once("</h2>"))
            .map(|(heading, _)| heading);
        let expected = category.label().replace('&', "&#38;");
        assert_eq!(
            heading,
            Some(expected.as_str()),
            "{} heading: {html}",
            category.label()
        );
        assert!(!html.contains("type=\"password\""));
        let fallback = html.contains("Not available on this backend");
        if category == Category::Instructions {
            assert!(html.contains("<textarea") && !fallback);
        } else {
            assert!(fallback, "{} without content: {html}", category.label());
        }
    }
    for (category, name) in [
        (Category::Skills, "Example skill"),
        (Category::Integrations, "Example integration"),
    ] {
        let html = render_inventory(data(category));
        assert!(html.contains(name) && !html.contains("type=\"password\""));
    }
}

#[test]
fn category_rail_lists_only_offered_categories() {
    let html = render_with(
        data(Category::Instructions),
        vec![Category::General, Category::Instructions],
    );
    let rail = html
        .split_once("settings-category-strip")
        .and_then(|(_, tail)| tail.split_once("</nav>"))
        .unwrap()
        .0;
    assert!(rail.contains(">General</button>") && rail.contains(">Instructions</button>"));
    assert!(!rail.contains("Users &#38; access"));
    assert!(!rail.contains("Runtime &#38; data"));
    assert!(!rail.contains(">Skills</button>"));
}

#[test]
fn complete_metadata_and_private_fields_are_distinct_from_secret_values() {
    let mut data = data(Category::Skills);
    skills_inventory(&mut data).selected = Some("example-skill".into());
    let html = render_inventory(data);
    assert!(html.contains("Open shared skill editor"));
    assert!(html.contains("reference.md"));
    assert!(!html.contains("who attached"));
    assert!(!html.contains("type=\"password\""));
    assert!(!html.contains("settings-badge"));
    let html = render_inventory(self::data(Category::Integrations));
    assert!(
        html.contains("</h3><span class=\"settings-badge\">"),
        "inspector heading without actions keeps the bare badge: {html}"
    );
    assert!(!html.contains("settings-card-actions"));
}

#[test]
fn search_never_routes_to_categories_that_are_not_offered() {
    let offered = [Category::Account, Category::Models, Category::Instructions];
    let search = |query| search_controls(CONTROLS, &offered, query);
    assert!(search("private-host").is_empty());
    assert!(search("fallback").is_empty());
    assert_eq!(search("effort")[0].id, "tier");
}

#[test]
fn inventory_association_filter_separates_unattached_from_agent_members() {
    let mut data = data(Category::Skills);
    let inventory = skills_inventory(&mut data);
    let attached = InventoryItem {
        id: "attached".into(),
        agents: vec![("a".into(), "A".into())],
        ..inventory.items[0].clone()
    };
    inventory.items.push(attached);
    let ids = |inventory: &Inventory| -> Vec<String> {
        inventory
            .filtered()
            .into_iter()
            .map(|item| item.id)
            .collect()
    };
    inventory.association = "unattached".into();
    assert_eq!(ids(inventory), ["example-skill"]);
    inventory.association = "a".into();
    assert_eq!(ids(inventory), ["attached"]);
}

#[test]
fn agent_filter_lists_each_association_once_in_first_seen_order() {
    let mut data = data(Category::Skills);
    let inventory = skills_inventory(&mut data);
    let base = inventory.items[0].clone();
    for (id, agents) in [
        ("first", vec![("b", "B"), ("unattached", "Unattached")]),
        ("second", vec![("b", "B"), ("a", "A")]),
    ] {
        inventory.items.push(InventoryItem {
            id: id.into(),
            agents: agents
                .into_iter()
                .map(|(id, name)| (id.into(), name.into()))
                .collect(),
            ..base.clone()
        });
    }
    let html = render_inventory(data);
    let filter = html
        .split_once("settings-sr-only\">Agent</span>")
        .unwrap()
        .1
        .split_once("</select>")
        .unwrap()
        .0;
    let values: Vec<_> = filter
        .split("<option value=\"")
        .skip(1)
        .map(|option| option.split_once('"').unwrap().0)
        .collect();
    assert_eq!(values, ["", "unattached", "b", "a"]);
}

#[test]
fn strip_fade_marks_only_the_edges_with_hidden_content() {
    for (left, end, fade) in [
        (0.0, 0.0, (false, false)),
        (0.0, 200.0, (false, true)),
        (1.0, 200.0, (false, true)),
        (100.0, 200.0, (true, true)),
        (199.0, 200.0, (true, false)),
        (200.0, 200.0, (true, false)),
    ] {
        assert_eq!(fade_edges(left, end), fade, "left {left}, end {end}");
    }
}

#[test]
fn search_only_exposes_supplied_live_controls() {
    let controls = [ControlDestination {
        category: Category::General,
        id: "display",
        label: "Conversation display",
        keywords: "font history batch",
    }];
    let search = |query| search_controls(&controls, &Category::ALL, query);
    assert_eq!(search("font")[0].id, "display");
    for unavailable in ["password", "retention", "alerts", "invite", "appearance"] {
        assert!(search(unavailable).is_empty());
    }
}

#[test]
fn controlled_category_slot_replaces_fallback_without_replacing_shell() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let data = data(Category::General);
        rsx! { SettingsView {
            data, categories: Category::ALL.to_vec(), controls: CONTROLS.to_vec(), on_intent: |_| {},
            category_content: Some(rsx! { section { id: "live-preferences", "Actual browser preferences" } }),
        } }
    }
    let html = render_root(root);
    assert!(html.contains("Actual browser preferences"));
    assert!(html.contains("Search settings controls"));
    assert!(!html.contains("Not available on this backend"));
}

#[test]
fn files_and_agents_are_real_searchable_filtered_sections() {
    for (query, category, id) in [
        ("download", Category::Files, "files"),
        ("restore", Category::Agents, "agent-management"),
    ] {
        assert!(search(query)
            .iter()
            .any(|result| result.category == category && result.id == id));
        assert!(search_controls(CONTROLS, &[Category::General], query).is_empty());
    }
    fn root() -> dioxus::prelude::Element {
        use dioxus::prelude::*;
        let data = data(Category::Files);
        rsx! { SettingsView { data, categories: Category::ALL.to_vec(), controls: CONTROLS.to_vec(), on_intent: |_| {}, category_content: rsx! { section { id:"settings-files", "Live inventory" } } } }
    }
    let html = render_root(root);
    assert!(html.contains("Live inventory"));
    assert!(html.contains("settings-files"));
}

#[test]
fn list_categories_use_list_inspector_and_rail_has_no_select() {
    let html = render(data(Category::Skills));
    assert!(html.contains("settings-category-strip"));
    assert!(!html.contains("<select id=\"settings-category\""));
    let html = render_inventory(data(Category::Skills));
    assert!(html.contains("class=\"settings-split\""));
    assert!(html.contains("settings-split-toolbar"));
    assert_eq!(
        html.matches("aria-selected=\"true\"").count(),
        1,
        "first row auto-selected"
    );
    assert!(!html.contains("All items"));
    assert!(!html.contains("definitions · Read only"));
    assert!(
        !render(data(Category::Instructions)).contains("class=\"settings-split\""),
        "simple categories stay single column"
    );
}

#[test]
fn header_slot_holds_tool_approval_refresh_and_body_omits_it_when_settings_fail() {
    use dioxus::prelude::*;
    use tool_approval::{ToolApprovalData, ToolApprovalRefresh, ToolApprovalView};
    fn root() -> Element {
        let approval = ToolApprovalData {
            error: Some("Could not load tool approval settings".into()),
            ..Default::default()
        };
        rsx! { SettingsView {
            data: data(Category::ToolApproval), categories: Category::ALL.to_vec(), controls: CONTROLS.to_vec(), on_intent: |_| {},
            category_actions: rsx! { ToolApprovalRefresh { busy: false, on_refresh: |_| {} } },
            category_content: rsx! { ToolApprovalView { data: approval, on_intent: |_| {} } },
        } }
    }
    let page = render_root(root);
    let (head, body) = page
        .split_once("data-category=\"tool-approval\"")
        .unwrap()
        .1
        .split_once("</header>")
        .unwrap();
    assert!(head.contains("aria-label=\"Refresh tool approval\""));
    assert!(head.contains(">Refresh</button>"));
    assert!(!body.contains("aria-label=\"Refresh tool approval\""));
    assert!(body.contains("role=\"alert\">Could not load tool approval settings"));
}
