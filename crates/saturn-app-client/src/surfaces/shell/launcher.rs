//! Canonical Ctrl+E palette. Search selects; only Enter/click navigates.
use super::{AgentAvatar, AgentRow, NavigationModel, ShellIntent};
use dioxus::prelude::*;

fn results(model: &NavigationModel) -> Vec<(&AgentRow, bool)> {
    let query = model.launcher_query.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if query.is_empty() {
        for id in model.recent_agents.iter().take(5) {
            if let Some(agent) = model.agents.iter().find(|agent| &agent.id == id) {
                if seen.insert(agent.id.as_str()) {
                    rows.push((agent, true));
                }
            }
        }
    }
    let mut agents = model
        .agents
        .iter()
        .filter_map(|agent| {
            let name = agent.name.to_lowercase();
            (name.contains(&query) || agent.id.to_lowercase().contains(&query))
                .then_some((name, agent))
        })
        .collect::<Vec<_>>();
    agents.sort_by(|(a, left), (b, right)| a.cmp(b).then_with(|| left.id.cmp(&right.id)));
    for (_, agent) in agents {
        if seen.insert(agent.id.as_str()) {
            rows.push((agent, false));
        }
    }
    rows
}
fn can_create(model: &NavigationModel, rows: &[(&AgentRow, bool)]) -> bool {
    model.launcher_create && rows.is_empty() && !model.launcher_query.trim().is_empty()
}
fn step(index: usize, len: usize, backwards: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if backwards {
        (index.min(len - 1) + len - 1) % len
    } else {
        (index + 1) % len
    }
}
fn pointer_moved(previous: &mut Option<(f64, f64)>, point: (f64, f64)) -> bool {
    let moved = *previous != Some(point);
    *previous = Some(point);
    moved
}
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[component]
fn Highlight(name: String, query: String) -> Element {
    // ASCII names use byte-preserving case folding; Unicode is rendered intact
    // rather than using lowercased byte indices against the original string.
    let query = query.trim();
    let found = (name.is_ascii() && query.is_ascii() && !query.is_empty())
        .then(|| name.to_lowercase().find(&query.to_lowercase()))
        .flatten();
    if let Some(start) = found {
        let end = start + query.len();
        let (before, hit, after) = (&name[..start], &name[start..end], &name[end..]);
        rsx! { "{before}" mark { "{hit}" } "{after}" }
    } else {
        rsx! { "{name}" }
    }
}

#[component]
pub(super) fn AgentLauncher(
    id: String,
    navigation: NavigationModel,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    let mut selected = use_signal(|| 0usize);
    let mut pointer_position = use_signal(|| None::<(f64, f64)>);
    let rows = results(&navigation);
    let create = can_create(&navigation, &rows);
    let pending = navigation.launcher_pending;
    let index = selected().min(rows.len().saturating_sub(1));
    let active_id = rows.get(index).map(|(row, _)| row.id.clone());
    let row_ids: Vec<_> = rows.iter().map(|(row, _)| row.id.clone()).collect();
    let list_id = format!("{id}-results");
    let active_option = if create {
        Some(format!("{id}-create"))
    } else {
        active_id
            .as_ref()
            .map(|agent| format!("{id}-result-{agent}"))
    };
    let query = navigation.launcher_query.clone();
    let create_name = query.trim().to_owned();
    let keyboard_id = id.clone();
    let search_id = format!("{id}-search");
    rsx! {
        crate::ui::DialogFrame { id: id.clone(), title: "Agents", class: "ui-shell-launcher-dialog",
            on_close: move |_| on_intent.call(ShellIntent::ToggleLauncher),
            div { class: "ui-shell-launcher",
                div { class: "ui-shell-launcher-search",
                    svg { view_box: "0 0 24 24", fill: "none", "aria-hidden": "true",
                        circle { cx: "10.5", cy: "10.5", r: "6.5", stroke: "currentColor", stroke_width: "1.5" }
                        path { d: "m16 16 4.5 4.5", stroke: "currentColor", stroke_width: "1.5", stroke_linecap: "round" }
                    }
                    input { id: search_id, r#type: "text", role: "combobox", autocomplete: "off",
                        aria_label: "Find agent", aria_autocomplete: "list", aria_expanded: "true",
                        aria_controls: list_id.clone(), aria_activedescendant: active_option,
                        placeholder: "Type to start searching...", value: query.clone(),
                        onmounted: move |event| async move { let _ = event.data().set_focus(true).await; },
                        oninput: move |event| { selected.set(0); on_intent.call(ShellIntent::LauncherQuery(event.value())); },
                        onkeydown: move |event| {
                            if event.is_composing() { return; }
                            if pending && create && event.key() == Key::Enter { event.prevent_default(); event.stop_propagation(); return; }
                            match event.key() {
                                Key::ArrowDown | Key::ArrowUp => {
                                    event.prevent_default(); event.stop_propagation();
                                    let next = step(*selected.peek(), row_ids.len(), event.key()==Key::ArrowUp);
                                    selected.set(next);
                                    if let Some(agent) = row_ids.get(next) { scroll_result(&format!("{keyboard_id}-result-{agent}")); }
                                }
                                Key::Enter => {
                                    event.prevent_default(); event.stop_propagation();
                                    if create {
                                        on_intent.call(ShellIntent::CreateAgentNamed(create_name.clone()));
                                    } else if let Some(agent) = row_ids.get((*selected.peek()).min(row_ids.len().saturating_sub(1))) {
                                        on_intent.call(ShellIntent::SelectAgent(agent.clone()));
                                    }
                                }
                                _ => {}
                            }
                        },
                    }
                    button { class: "ui-shell-launcher-esc", r#type: "button", aria_label: "Close Agents",
                        onclick: move |_| on_intent.call(ShellIntent::ToggleLauncher), "Esc" }
                }
                div { id: list_id, class: "ui-shell-launcher-results", role: "listbox", aria_label: "Agents",
                    if create {
                        div { class: "ui-shell-launcher-group", role: if navigation.launcher_error.is_some() { "alert" } else { "presentation" },
                            title: navigation.launcher_error.clone().unwrap_or_default(),
                            if navigation.launcher_error.is_some() { "Couldn’t create agent" } else { "No agents found" }
                        }
                        button { id: format!("{id}-create"), class: "ui-shell-launcher-result selected",
                            role: "option", aria_selected: "true", aria_busy: pending.to_string(),
                            tabindex: "-1", r#type: "button", disabled: pending,
                            onclick: { let name = navigation.launcher_query.trim().to_owned(); move |_| on_intent.call(ShellIntent::CreateAgentNamed(name.clone())) },
                            span { class: "ui-shell-launcher-avatar", aria_hidden: "true", "+" }
                            span { class: "ui-shell-launcher-name", if pending { "Creating…" } else { if navigation.launcher_error.is_some() { "Retry creating “{navigation.launcher_query.trim()}”" } else { "Create “{navigation.launcher_query.trim()}”" } } }
                            span { class: "ui-shell-launcher-enter", aria_hidden: "true", "↵" }
                        }
                    } else if rows.is_empty() {
                        div { class: "ui-shell-launcher-empty", role: "status",
                            b { "No agents found" } "Try a different name or ID." }
                    }
                    for (position, (agent, recent)) in rows.iter().copied().enumerate() {
                        if position == 0 || rows[position-1].1 != recent {
                            div { class: "ui-shell-launcher-group", if recent { "Recent agents" }
                                else if query.trim().is_empty() { "Agents" } else { "Matching agents" } }
                        }
                        button { id: format!("{id}-result-{}", agent.id),
                            class: if position==index { "ui-shell-launcher-result selected" } else { "ui-shell-launcher-result" },
                            role: "option", aria_selected: (position==index).to_string(), tabindex: "-1", r#type: "button",
                            // Scrolling under a stationary cursor emits enter/over
                            // events. Only a genuine coordinate change restores
                            // pointer selection after keyboard navigation.
                            onpointermove: move |event| {
                                let point=event.client_coordinates();
                                let mut previous=*pointer_position.peek();
                                if pointer_moved(&mut previous,(point.x,point.y)) {
                                    pointer_position.set(previous);
                                    if *selected.peek() != position { selected.set(position); }
                                }
                            },
                            onclick: { let agent_id=agent.id.clone(); move |_| on_intent.call(ShellIntent::SelectAgent(agent_id.clone())) },
                            span { class: "ui-shell-launcher-avatar", aria_hidden: "true", AgentAvatar { agent: agent.clone() } }
                            span { class: "ui-shell-launcher-name", Highlight { name: agent.name.clone(), query: query.clone() } }
                            span { class: "ui-shell-launcher-id", title: agent.id.clone(), Highlight { name: short_id(&agent.id), query: query.clone() } }
                            span { class: "ui-shell-launcher-enter", aria_hidden: "true", "↵" }
                        }
                    }
                }
                footer { class: "ui-shell-launcher-footer",
                    span { kbd { "↑ ↓" } "Navigate" }
                    span { kbd { "↵" } if create { "Create agent" } else { "Open agent" } }
                    span { kbd { "Esc" } "Close" }
                    span { class: "ui-shell-launcher-footer-note", "Ctrl+E" }
                }
            }
        }
    }
}
fn scroll_result(id: &str) {
    #[cfg(target_arch = "wasm32")]
    if let Some(element) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(id))
    {
        if let Some(parent) = element.parent_element() {
            let target = element.get_bounding_client_rect();
            let bounds = parent.get_bounding_client_rect();
            let delta = if target.top() < bounds.top() {
                target.top() - bounds.top()
            } else if target.bottom() > bounds.bottom() {
                target.bottom() - bounds.bottom()
            } else {
                0.
            };
            parent.set_scroll_top(parent.scroll_top() + delta.round() as i32);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}
#[cfg(test)]
mod tests {
    use super::*;
    fn agent(id: &str, name: &str) -> AgentRow {
        AgentRow {
            avatar_src: None,
            id: id.into(),
            name: name.into(),
            role: String::new(),
            initial: "A".into(),
            shape: super::super::AvatarShape::Circle,
            depth: 0,
            status: super::super::AgentStatus::Idle,
            stale: false,
            favorite: false,
        }
    }
    #[test]
    fn only_production_unmatched_nonblank_queries_offer_creation() {
        let mut model = NavigationModel {
            agents: vec![agent("atlas", "Atlas")],
            launcher_create: true,
            ..Default::default()
        };
        for query in ["", " ", "AtL", "atlas"] {
            model.launcher_query = query.into();
            assert!(!can_create(&model, &results(&model)));
        }
        model.launcher_query = " Orchid ".into();
        assert!(can_create(&model, &results(&model)));
        model.launcher_create = false;
        assert!(!can_create(&model, &results(&model)));
    }
    #[test]
    fn stationary_pointer_cannot_steal_keyboard_target_after_scroll() {
        let mut point = None;
        assert!(pointer_moved(&mut point, (720.0, 250.0)));
        assert!(!pointer_moved(&mut point, (720.0, 250.0)));
        assert!(pointer_moved(&mut point, (721.0, 250.0)));
        assert!(!pointer_moved(&mut point, (721.0, 250.0)));
    }
    #[test]
    fn filtering_defaults_to_first_match_and_recent_ids_do_not_duplicate_agents() {
        let mut model = NavigationModel {
            agents: vec![agent("beta", "Beta"), agent("alpha", "Alpha")],
            recent_agents: vec!["beta".into(), "beta".into(), "missing".into()],
            ..Default::default()
        };
        assert_eq!(
            results(&model)
                .iter()
                .map(|(row, recent)| (row.id.as_str(), *recent))
                .collect::<Vec<_>>(),
            [("beta", true), ("alpha", false)]
        );
        model.launcher_query = "ALP".into();
        assert_eq!(
            results(&model)
                .iter()
                .map(|(row, _)| row.id.as_str())
                .collect::<Vec<_>>(),
            ["alpha"]
        );
        model.launcher_query = "no matches".into();
        assert!(results(&model).is_empty());
    }
    #[test]
    fn launcher_preserves_case_insensitive_order_id_ties_and_duplicate_suppression() {
        let model = NavigationModel {
            agents: vec![
                agent("b", "Ágent"),
                agent("a", "ágent"),
                agent("a", "ágent"),
                agent("c", "Beta"),
            ],
            ..Default::default()
        };
        assert_eq!(
            results(&model)
                .iter()
                .map(|(row, _)| row.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
    }
    #[test]
    fn launcher_reuses_each_canonical_photo_or_fallback_without_changing_identity() {
        fn fixture() -> Element {
            let mut photo = agent("photo-id", "Same name");
            photo.avatar_src = Some("/api/v1/files/photo.png".into());
            let mut fallback = agent("fallback-id", "Same name");
            fallback.initial = "Z".into();
            rsx! { AgentLauncher { id: "icons", navigation: NavigationModel {
                agents: vec![photo, fallback], ..Default::default()
            }, on_intent: |_| {} } }
        }
        let mut dom = VirtualDom::new(fixture);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("id=\"icons-result-photo-id\""));
        assert!(html.contains("id=\"icons-result-fallback-id\""));
        assert_eq!(html.matches("class=\"ui-shell-avatar-image\"").count(), 1);
        assert!(html.contains("src=\"/api/v1/files/photo.png\""));
        assert!(html.contains("class=\"ui-shell-avatar-glyph\">Z</span>"));
        assert_eq!(html.matches("role=\"option\"").count(), 2);
    }

    #[test]
    fn arrows_wrap_and_empty_search_never_selects_an_absent_row() {
        assert_eq!(step(0, 3, true), 2);
        assert_eq!(step(2, 3, false), 0);
        assert_eq!(step(0, 0, false), 0);
    }
}
