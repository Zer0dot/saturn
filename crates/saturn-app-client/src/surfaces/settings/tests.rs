use super::*;

#[test]
fn settings_has_exact_confirmed_categories_and_controls_only_search() {
    assert_eq!(Category::ALL.len(), 14);
    assert_eq!(
        Category::ALL
            .iter()
            .filter(|category| category.personal())
            .count(),
        3
    );
    assert_eq!(search_controls("tokens")[0].category, Category::Models);
    assert_eq!(search_controls("private-host")[0].id, "hosts");
    assert!(search_controls("example skill").is_empty());
    assert!(search_controls("   ").is_empty());
    assert!(search_controls("EXA")
        .iter()
        .all(|result| result.category == Category::Connections));
    assert!(CONTROLS.iter().all(|control| !control.category.inventory()));
}

#[test]
fn staged_forms_compare_actual_saved_values_and_do_not_commit_noops() {
    let mut draft = FormDraft::new(&[("text", "saved")]);
    draft.commit();
    assert!(draft.state == crate::ui::EditorState::Ready);
    draft.edit("text".into(), "changed".into());
    assert!(draft.dirty());
    draft.state = crate::ui::EditorState::Conflict;
    draft.edit("text".into(), "saved".into());
    assert!(!draft.dirty());
    assert!(draft.state == crate::ui::EditorState::Ready);
}

#[test]
fn pending_form_cannot_reset_or_edit_its_submitted_values() {
    let mut draft = FormDraft::new(&[("text", "saved")]);
    draft.edit("text".into(), "submitted".into());
    draft.state = crate::ui::EditorState::Saving;
    draft.reset();
    draft.edit("text".into(), "replacement".into());
    assert_eq!(draft.value("text"), "submitted");
    assert_eq!(draft.saved.get("text").unwrap(), "saved");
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
        role: Role::Admin,
        query: String::new(),
        highlight: None,
        load: LoadState::Ready,
        forms: [(
            FormId::Instructions,
            FormDraft::new(&[("text", "Keep updates concise.")]),
        )]
        .into_iter()
        .collect(),
        close_guard: false,
        feedback: crate::ui::FeedbackState::Idle,
        notice: None,
        reduce_motion: false,
        desktop_alerts: false,
        alert_permission: String::new(),
        email: String::new(),
        verification: String::new(),
        timezone: String::new(),
        identity: String::new(),
        sign_in_methods: Vec::new(),
        shortcuts: Vec::new(),
        shortcut_conflict: None,
        users: Vec::new(),
        invitation: None,
        providers: Vec::new(),
        configurations: Vec::new(),
        model_efforts: Vec::new(),
        search_credentials: Vec::new(),
        repository_grants: Vec::new(),
        tiers: Vec::new(),
        hosts: Vec::new(),
        inventories: [
            (Category::Skills, skill.clone()),
            (Category::Integrations, item("Example integration")),
            (Category::GeneratedTools, item("Example tool")),
        ]
        .into_iter()
        .map(|(category, item)| Inventory {
            category,
            state: LoadState::Ready,
            query: String::new(),
            kind: String::new(),
            association: String::new(),
            origin: String::new(),
            status: String::new(),
            selected: None,
            items: vec![item],
        })
        .collect(),
        base_instructions: String::new(),
        paused: false,
        concurrency: String::new(),
        cleanup: false,
        cleanup_days: String::new(),
        browser_connection: String::new(),
        rtk_estimate: None,
        deleted_agents: Vec::new(),
        confirmation: None,
        protected_request: None,
        tool_approval: Default::default(),
    }
}

fn render_with(data: SettingsData, capabilities: SettingsCapabilities) -> String {
    use dioxus::prelude::*;
    fn root(props: (SettingsData, SettingsCapabilities)) -> Element {
        let (data, capabilities) = props;
        rsx! { SettingsView { data, capabilities, on_intent: |_| {}, on_editor_request: |_| {} } }
    }
    let mut dom = VirtualDom::new_with_props(root, (data, capabilities));
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn render(data: SettingsData) -> String {
    render_with(data, SettingsCapabilities::default())
}

fn skills_inventory(data: &mut SettingsData) -> &mut Inventory {
    data.inventories
        .iter_mut()
        .find(|i| i.category == Category::Skills)
        .unwrap()
}

#[test]
fn pending_save_disables_discard_and_only_the_pending_editor_controls() {
    fn button_attributes<'a>(html: &'a str, label: &str) -> &'a str {
        html.split_once(label)
            .unwrap()
            .0
            .rsplit_once("<button")
            .unwrap()
            .1
    }
    fn textarea_disabled(html: &str) -> bool {
        html.split_once("<textarea")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0
            .contains("disabled")
    }
    let mut pending = data(Category::Instructions);
    pending.close_guard = true;
    let mut form = FormDraft::new(&[("text", "saved")]);
    form.edit("text".into(), "submitted guidance".into());
    form.state = crate::ui::EditorState::Saving;
    pending.forms.insert(FormId::Instructions, form);
    let html = render(pending);
    assert!(button_attributes(&html, "Discard &#38; close").contains("disabled"));
    assert!(button_attributes(&html, ">Reset</button>").contains("disabled"));
    assert!(textarea_disabled(&html));

    let mut other = data(Category::Instructions);
    other.close_guard = true;
    let mut account = FormDraft::new(&[("name", "saved")]);
    account.edit("name".into(), "submitted name".into());
    account.state = crate::ui::EditorState::Saving;
    other.forms.insert(FormId::Account, account);
    let mut instructions = FormDraft::new(&[("text", "saved")]);
    instructions.edit("text".into(), "other draft".into());
    other.forms.insert(FormId::Instructions, instructions);
    let html = render(other);
    assert!(!html.contains("<fieldset"));
    assert!(!button_attributes(&html, ">Reset</button>").contains("disabled"));
    assert!(!button_attributes(&html, ">Apply</button>").contains("disabled"));
    assert!(!textarea_disabled(&html));
    assert!(button_attributes(&html, "Discard &#38; close").contains("disabled"));
}

#[test]
fn every_category_renders_for_both_roles_without_runtime_context() {
    for role in [Role::Admin, Role::Member] {
        for category in Category::ALL {
            let html = render(SettingsData {
                role,
                ..data(category)
            });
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
            match category {
                Category::Skills => assert!(html.contains("Example skill")),
                Category::Integrations => assert!(html.contains("Example integration")),
                Category::GeneratedTools => assert!(html.contains("Example tool")),
                Category::Instructions => assert!(html.contains("<textarea") && !fallback),
                _ => assert!(fallback, "{} without content: {html}", category.label()),
            }
        }
    }
}

#[test]
fn category_rail_lists_only_capability_allowed_categories() {
    let html = render_with(
        data(Category::Instructions),
        SettingsCapabilities {
            categories: Some(vec![Category::General, Category::Instructions]),
            ..Default::default()
        },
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
    let html = render(data);
    assert!(html.contains("Open shared skill editor"));
    assert!(html.contains("reference.md"));
    assert!(!html.contains("who attached"));
    assert!(!html.contains("type=\"password\""));
}

#[test]
fn capability_search_never_routes_to_unavailable_controls() {
    let capabilities = SettingsCapabilities {
        categories: Some(vec![
            Category::Account,
            Category::Models,
            Category::Instructions,
        ]),
        forms: Some(vec![FormId::Account, FormId::Tier, FormId::Instructions]),
        tier_fallback: false,
        ..Default::default()
    };
    assert!(capabilities.search("private-host").is_empty());
    assert!(capabilities.search("tokens").is_empty());
    assert!(capabilities.search("fallback").is_empty());
    assert_eq!(capabilities.search("effort")[0].id, "tier");
    assert!(SettingsCapabilities::default().allows(Category::Runtime));
    assert!(SettingsCapabilities::default().allows_form(FormId::Provider));
}

#[test]
fn unknown_inventory_membership_is_not_rendered_as_unattached_or_filtered() {
    for selected in [false, true] {
        let mut data = data(Category::Skills);
        let inventory = skills_inventory(&mut data);
        inventory.association = "not-a-known-agent".into();
        inventory.selected = selected.then(|| inventory.items[0].id.clone());
        let html = render_with(
            data,
            SettingsCapabilities {
                inventory_associations: false,
                ..Default::default()
            },
        );
        assert!(!html.contains("Unattached") && !html.contains("agent(s)"));
        assert!(!html.contains("<dt>Agents</dt>"));
        assert!(!html.contains("No matching definitions"));
        assert!(!html.contains("settings-filter\">Agent"));
    }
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
fn inspector_heading_without_actions_keeps_the_bare_badge() {
    let mut data = data(Category::Skills);
    let inventory = skills_inventory(&mut data);
    inventory.selected = Some(inventory.items[0].id.clone());
    let html = render(data);
    assert!(
        html.contains("</h3><span class=\"settings-badge\">"),
        "{html}"
    );
    assert!(!html.contains("settings-card-actions"));
}

#[test]
fn production_search_only_exposes_supplied_live_controls() {
    let capabilities = SettingsCapabilities {
        controls: Some(vec![ControlDestination {
            category: Category::General,
            id: "display",
            label: "Conversation display",
            keywords: "font history batch",
        }]),
        ..Default::default()
    };
    assert_eq!(capabilities.search("font")[0].id, "display");
    for unavailable in ["password", "retention", "alerts", "invite", "appearance"] {
        assert!(capabilities.search(unavailable).is_empty());
    }
}

#[test]
fn controlled_category_slot_replaces_fallback_without_replacing_shell() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let data = data(Category::General);
        rsx! { SettingsView {
            data, on_intent: |_| {}, on_editor_request: |_| {},
            category_content: Some(rsx! { section { id: "live-preferences", "Actual browser preferences" } }),
        } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Actual browser preferences"));
    assert!(html.contains("Search settings controls"));
    assert!(!html.contains("Not available on this backend"));
}

#[test]
fn files_and_agents_are_real_searchable_capability_filtered_sections() {
    for (query, category, id) in [
        ("download", Category::Files, "files"),
        ("restore", Category::Agents, "agent-management"),
    ] {
        let results = SettingsCapabilities::default().search(query);
        assert!(results
            .iter()
            .any(|result| result.category == category && result.id == id));
        assert!(SettingsCapabilities {
            categories: Some(vec![Category::General]),
            ..Default::default()
        }
        .search(query)
        .is_empty());
    }
    fn root() -> dioxus::prelude::Element {
        use dioxus::prelude::*;
        let data = data(Category::Files);
        rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {}, category_content: rsx! { section { id:"settings-files", "Live inventory" } } } }
    }
    let mut dom = dioxus::prelude::VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Live inventory"));
    assert!(html.contains("settings-files"));
}

#[test]
fn list_categories_use_list_inspector_and_rail_has_no_select() {
    let html = render(data(Category::Skills));
    assert!(html.contains("settings-category-strip"));
    assert!(!html.contains("<select id=\"settings-category\""));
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
            data: data(Category::ToolApproval), on_intent: |_| {}, on_editor_request: |_| {},
            category_actions: rsx! { ToolApprovalRefresh { busy: false, on_refresh: |_| {} } },
            category_content: rsx! { ToolApprovalView { data: approval, readonly: false, refresh_in_header: true, on_intent: |_| {} } },
        } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let page = dioxus_ssr::render(&dom);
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
