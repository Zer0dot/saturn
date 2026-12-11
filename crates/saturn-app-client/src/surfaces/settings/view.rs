use super::split::{effective_selection, ListInspector, ListRow};
use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::{
    ActionButton, ButtonTone, DialogFrame, EditorState, Feedback, FeedbackState, StagedTextEditor,
    ToggleField,
};
use dioxus::prelude::*;

fn reveal_control(id: Option<String>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(id) = id {
        if let Some(element) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(&format!("settings-{id}")))
        {
            element.scroll_into_view_with_bool(true);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

/// Edge-fade state of the narrow category strip: (scrolled from start, more after).
fn strip_edges() -> (bool, bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(strip) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("settings-category-strip"))
    {
        let left = strip.scroll_left();
        let end = strip.scroll_width() - strip.client_width();
        return (left > 1, left < end - 1);
    }
    (false, false)
}

/// Keeps the current category visible when the strip opens scrolled.
fn reveal_current_category() {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(strip) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id("settings-category-strip"))
        else {
            return;
        };
        let Some(current) = strip
            .query_selector("[aria-current=page]")
            .ok()
            .flatten()
            .and_then(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
        else {
            return;
        };
        if strip.scroll_width() > strip.client_width() {
            strip.set_scroll_left(current.offset_left() - 12);
        }
    }
}

fn section_class(data: &SettingsData, id: &str) -> String {
    if data.highlight.as_deref() == Some(id) {
        "settings-section settings-highlight".into()
    } else {
        "settings-section".into()
    }
}

#[component]
pub fn SettingsView(
    data: SettingsData,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
    #[props(default)] capabilities: SettingsCapabilities,
    #[props(default)] category_content: Option<Element>,
    /// Category-wide actions shown beside the category title.
    #[props(default)]
    category_actions: Option<Element>,
) -> Element {
    let category = data.category;
    let categories: Vec<_> = Category::ALL
        .into_iter()
        .filter(|c| capabilities.allows(*c))
        .collect();
    let search_results = capabilities.search(&data.query);
    let readonly = data.readonly();
    // (more before, more after) for the narrow horizontal category strip.
    let mut fade = use_signal(|| (false, false));
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-settings.css") }
        if data.open {
            DialogFrame { id: "settings-lane-dialog", title: "Settings", class: "ui-settings-dialog settings-lane",
                on_close: move |_| on_intent.call(SettingsIntent::Close),
                div { class: "settings-searchbar",
                    label { class: "settings-sr-only", r#for: "settings-control-search", "Search settings controls" }
                    input { id: "settings-control-search", class: "settings-input", r#type: "search",
                        placeholder: "Search settings", value: data.query.clone(),
                        oninput: move |event| on_intent.call(SettingsIntent::Search(event.value())),
                    }
                    if capabilities.role_badge && data.role == Role::Member { span { class: "settings-badge", "Member" } }
                }
                div { class: "ui-settings-layout",
                    nav { class: "ui-settings-nav settings-navigation", aria_label: "Settings categories",
                        "data-fade-start": fade().0.to_string(), "data-fade-end": fade().1.to_string(),
                        div { id: "settings-category-strip", class: "settings-wide-nav",
                            onmounted: move |_| { reveal_current_category(); fade.set(strip_edges()); },
                            onresize: move |_| fade.set(strip_edges()),
                            onscroll: move |event: Event<ScrollData>| {
                                let left = event.scroll_left();
                                let end = f64::from(event.scroll_width() - event.client_width());
                                fade.set((left > 1.0, left < end - 1.0));
                            },
                            for personal in [true, false] {
                                p { class: "ui-nav-group", if personal { "Personal" } else { "Canvas" } }
                                for destination in categories.iter().copied().filter(|item| item.personal() == personal) {
                                    button { class: "ui-nav-button", r#type: "button",
                                        aria_current: if category == destination { Some("page") } else { None },
                                        onclick: move |_| on_intent.call(SettingsIntent::Navigate(destination)),
                                        "{destination.label()}"
                                    }
                                }
                            }
                        }
                    }
                    main { class: "ui-settings-content settings-content",
                        if !data.query.trim().is_empty() {
                            header { class: "settings-page-head", h2 { "Search settings" } }
                            if search_results.is_empty() { p { class: "ui-secondary", "No matching controls" } }
                            for result in search_results {
                                button { class: "settings-search-result", r#type: "button",
                                    onclick: move |_| on_intent.call(SettingsIntent::SearchResult(result.category, result.id.into())),
                                    span { "{result.label}" } span { class: "ui-secondary", "{result.category.label()}" }
                                }
                            }
                        } else {
                            header { class: "settings-page-head", "data-category": if category == Category::ToolApproval { "tool-approval" },
                                h2 { "{category.label()}" }
                                if capabilities.allows(category) {
                                    if let Some(actions) = category_actions.clone() {
                                        div { class: "settings-page-actions", {actions} }
                                    } else if category == Category::ToolApproval && category_content.is_none() && matches!(data.load, LoadState::Ready) {
                                        div { class: "settings-page-actions",
                                            tool_approval::ToolApprovalRefresh { busy: data.tool_approval.status.pending,
                                                on_refresh: move |_| on_intent.call(SettingsIntent::ToolApproval(tool_approval::ToolApprovalIntent::Reload)) }
                                        }
                                    }
                                }
                            }
                            if readonly { p { class: "settings-scope", "Canvas configuration · Read only" } }
                            if !capabilities.allows(category) {
                                p { class: "ui-secondary", "Not available on this backend" }
                            } else { match &data.load {
                                LoadState::Loading => rsx! { p { role: "status", "Loading {category.label()}…" } },
                                LoadState::Failed(error) => rsx! {
                                    p { class: "ui-error", role: "alert", "{error}" }
                                    ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
                                },
                                LoadState::Unavailable => rsx! { p { class: "ui-secondary", "Not available on this backend" } },
                                LoadState::Ready => rsx! {
                                    div { class: "settings-category-page", onmounted: { let highlight = data.highlight.clone(); move |_| reveal_control(highlight.clone()) },
                                    if let Some(content) = category_content.clone() { {content} } else { match category {
                                        Category::General => rsx! { General { data: data.clone(), on_intent } },
                                        Category::Account if capabilities.allows_form(FormId::Account) => rsx! { Account { data: data.clone(), on_intent, allow_auth_actions: capabilities.account_auth_actions } },
                                        Category::Keyboard => rsx! { Keyboard { data: data.clone(), on_intent } },
                                        Category::Users => rsx! { Users { data: data.clone(), on_intent } },
                                        Category::Models => rsx! { Models { data: data.clone(), on_intent, capabilities: capabilities.clone() } },
                                        Category::Instructions if capabilities.allows_form(FormId::Instructions) => rsx! { Instructions { data: data.clone(), on_intent } },
                                        Category::Connections => rsx! { Connections { data: data.clone(), on_intent } },
                                        Category::ToolApproval => rsx! { tool_approval::ToolApprovalView { data: data.tool_approval.clone(), readonly, refresh_in_header: true,
                                            on_intent: move |intent| on_intent.call(SettingsIntent::ToolApproval(intent)) } },
                                        Category::Runtime => rsx! { Runtime { data: data.clone(), on_intent } },
                                        Category::Account | Category::Instructions | Category::Files | Category::Agents => rsx! { p { "Not available on this backend" } },
                                        _ => rsx! { InventoryView { data: data.clone(), show_associations: capabilities.inventory_associations, on_intent, on_editor_request } },
                                    } }
                                    }
                                },
                            } }
                        }
                    }
                }
                div { class: "settings-status", Feedback { state: data.feedback.clone() }
                    if let Some(notice) = data.notice.clone() { p { role: "status", "{notice}" } }
                }
                if data.close_guard && (data.dirty() || data.saving()) {
                    div { class: "ui-close-guard", role: "alert",
                        span { "Unapplied changes" }
                        if data.saving() { span { role: "status", "Saving…" } }
                        div { class: "ui-actions",
                            ActionButton { label: "Keep editing", onclick: move |_| on_intent.call(SettingsIntent::KeepEditing) }
                            ActionButton { label: "Discard & close", tone: ButtonTone::Danger, disabled: data.saving(),
                                onclick: move |_| on_intent.call(SettingsIntent::DiscardAndClose) }
                        }
                    }
                }
            }
            if let Some(confirmation) = data.confirmation.clone() {
                ConfirmationView { confirmation, on_intent }
            }
            if let Some(request) = data.protected_request.clone() {
                DialogFrame { id: "settings-protected-ask", title: request, class: "settings-lane settings-small-dialog",
                    on_close: move |_| on_intent.call(SettingsIntent::DismissProtectedRequest),
                    div { class: "settings-dialog-body",
                        p { class: "settings-badge", "Protected Ask" }
                        p { "Protected credential or reauthentication handoff. No secret is collected in this preview." }
                        ActionButton { label: "Close", onclick: move |_| on_intent.call(SettingsIntent::DismissProtectedRequest) }
                    }
                }
            }
        }
    }
}

#[component]
fn General(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    rsx! {
        section { id: "settings-appearance", class: section_class(&data, "appearance"),
            div { class: "ui-setting-row", span { "Appearance" } span { class: "ui-value", "Dark" } }
        }
        section { id: "settings-motion", class: section_class(&data, "motion"),
            ToggleField { id: "settings-reduce-motion", label: "Reduce motion", checked: data.reduce_motion,
                onchange: move |value| on_intent.call(SettingsIntent::ReduceMotion(value)) }
        }
        section { id: "settings-alerts", class: section_class(&data, "alerts"),
            ToggleField { id: "settings-alert-toggle", label: "Needs you desktop alerts", checked: data.desktop_alerts,
                onchange: move |value| on_intent.call(SettingsIntent::DesktopAlerts(value)) }
            span { class: "settings-caption", "{data.alert_permission}" }
            details { class: "ui-base", summary { "Alert details" }
                p { "Only while Saturn is unfocused. Agent name and short request preview; never secret values. Once per request, across this user’s browser windows." }
            }
        }
    }
}

#[component]
fn TextField(
    id: FormId,
    draft: FormDraft,
    name: String,
    label: String,
    #[props(default)] readonly: bool,
    #[props(default)] multiline: bool,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let input_id = format!("settings-{:?}-{name}", id).to_lowercase();
    let value = draft.value(&name);
    let disabled = draft.state.is_busy();
    rsx! {
        div { class: "settings-field",
            label { r#for: input_id.clone(), "{label}" }
            if multiline {
                textarea { id: input_id.clone(), class: "ui-textarea", value, readonly, disabled,
                    oninput: move |event| on_intent.call(SettingsIntent::Edit(id, name.clone(), event.value())) }
            } else {
                input { id: input_id.clone(), class: "settings-input", value, readonly, disabled,
                    oninput: move |event| on_intent.call(SettingsIntent::Edit(id, name.clone(), event.value())) }
            }
        }
    }
}

#[component]
fn ChoiceField(
    id: FormId,
    draft: FormDraft,
    name: String,
    label: String,
    options: Vec<(String, String)>,
    #[props(default)] readonly: bool,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let input_id = format!("settings-{:?}-{name}", id).to_lowercase();
    rsx! {
        div { class: "settings-field settings-choice",
            label { r#for: input_id.clone(), "{label}" }
            select { id: input_id.clone(), class: "ui-select", value: draft.value(&name), disabled: readonly || draft.state.is_busy(),
                onchange: move |event| on_intent.call(SettingsIntent::Edit(id, name.clone(), event.value())),
                for (value, label) in options { option { value, "{label}" } }
            }
        }
    }
}

fn options(values: &[&str]) -> Vec<(String, String)> {
    values
        .iter()
        .map(|value| (value.to_string(), value.to_string()))
        .collect()
}

#[component]
fn FormFooter(
    id: FormId,
    draft: FormDraft,
    #[props(default)] readonly: bool,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let feedback = match &draft.state {
        EditorState::Ready => FeedbackState::Idle,
        EditorState::Saving => FeedbackState::Saving,
        EditorState::Saved => FeedbackState::Saved,
        EditorState::Failed(error) => FeedbackState::Error(error.clone()),
        EditorState::Conflict => FeedbackState::Error("Changed elsewhere. Draft kept.".into()),
    };
    rsx! {
        div { class: "ui-editor-footer",
            Feedback { state: feedback }
            if !readonly {
                div { class: "ui-actions",
                    if draft.state == EditorState::Conflict {
                        ActionButton { label: "Load saved version", onclick: move |_| on_intent.call(SettingsIntent::Reload(id)) }
                    }
                    ActionButton { label: "Reset", disabled: !draft.dirty() || draft.state.is_busy(),
                        onclick: move |_| on_intent.call(SettingsIntent::Reset(id)) }
                    ActionButton { label: if draft.state.is_busy() { "Applying…" } else { "Apply" }, tone: ButtonTone::Primary,
                        disabled: !draft.dirty() || draft.state == EditorState::Conflict, busy: draft.state.is_busy(),
                        onclick: move |_| on_intent.call(SettingsIntent::Apply(id)) }
                }
            }
        }
    }
}

#[component]
fn Account(
    data: SettingsData,
    on_intent: EventHandler<SettingsIntent>,
    allow_auth_actions: bool,
) -> Element {
    let draft = data.form(FormId::Account);
    rsx! {
        section { id: "settings-display-name", class: section_class(&data, "display-name"),
            div { class: "settings-avatar", aria_hidden: "true", {draft.value("name").chars().next().unwrap_or('·').to_string()} }
            TextField { id: FormId::Account, draft: draft.clone(), name: "name", label: "Display name", on_intent }
            FormFooter { id: FormId::Account, draft, on_intent }
        }
        if allow_auth_actions { section { id: "settings-sign-in", class: section_class(&data, "sign-in"),
            h3 { "Sign in" }
            div { class: "ui-setting-row", span { "Email" } span { class: "ui-value", "{data.email}" } }
            span { class: "settings-caption", "{data.verification}" }
            for method in data.sign_in_methods.clone() {
                div { class: "ui-setting-row", span { "{method}" }
                    if data.sign_in_methods.len() > 1 {
                        ActionButton { label: "Unlink", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest(format!("Unlink {method} · Reauthenticate"))) }
                    } else { span { class: "settings-badge", "Last sign-in method" } }
                }
            }
            div { class: "settings-action-row",
                ActionButton { label: "Change password", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest("Change password · Reauthenticate".into())) }
                ActionButton { label: "Link sign-in method", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest("Link sign-in method · Reauthenticate".into())) }
            }
        }
        }
        details { id: "settings-identity", class: section_class(&data, "identity"),
            summary { "Identity details" }
            div { class: "ui-setting-row", span { "User ID" } input { class: "settings-input settings-mono", aria_label: "Stable user ID", value: data.identity.clone(), readonly: true } }
            div { class: "ui-setting-row", span { "Time zone" } span { class: "ui-value", "{data.timezone}" } }
        }
        div { class: "settings-action-row",
            ActionButton { label: "Sign out", onclick: move |_| on_intent.call(SettingsIntent::SignOut) }
        }
    }
}

#[component]
fn Keyboard(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    rsx! {
        section { id: "settings-bindings", class: section_class(&data, "bindings"),
            for shortcut in data.shortcuts.clone() {
                div { class: "settings-shortcut-row",
                    label { r#for: format!("shortcut-{}", shortcut.id), "{shortcut.label}" }
                    input { id: format!("shortcut-{}", shortcut.id), class: "settings-input settings-chord",
                        aria_label: format!("{} shortcut", shortcut.label), value: shortcut.binding.clone(),
                        onkeydown: { let id = shortcut.id.clone(); move |event: KeyboardEvent| {
                            let key = event.key().to_string();
                            if key == "Tab" { return; }
                            let modifiers = event.modifiers();
                            let prefix = if modifiers.ctrl() || modifiers.meta() { "Ctrl/⌘+" } else { "" };
                            let alt = if modifiers.alt() { "Alt+" } else { "" };
                            let shift = if modifiers.shift() { "Shift+" } else { "" };
                            let binding = format!("{prefix}{alt}{shift}{key}");
                            if protected_shortcut(&binding) { on_intent.call(SettingsIntent::Shortcut(id.clone(), binding)); return; }
                            event.prevent_default(); event.stop_propagation();
                            if key == "Escape" { on_intent.call(SettingsIntent::CancelShortcut); return; }
                            if matches!(key.as_str(), "Control" | "Meta" | "Alt" | "Shift") { return; }
                            on_intent.call(SettingsIntent::Shortcut(id.clone(), binding));
                        } },
                    }
                    ActionButton { label: "Disable", onclick: {
                        let id = shortcut.id.clone(); move |_| on_intent.call(SettingsIntent::Shortcut(id.clone(), String::new()))
                    } }
                    ActionButton { label: "Reset", onclick: {
                        let id = shortcut.id.clone(); move |_| on_intent.call(SettingsIntent::ResetShortcut(id.clone()))
                    } }
                }
            }
            if let Some((target, occupied)) = data.shortcut_conflict.clone() {
                div { class: "settings-inline-confirm", role: "alert",
                    p { "Already assigned to {occupied}. Reassign to {target}?" }
                    div { class: "settings-action-row",
                        ActionButton { label: "Cancel", onclick: move |_| on_intent.call(SettingsIntent::CancelShortcut) }
                        ActionButton { label: "Reassign", tone: ButtonTone::Primary, onclick: move |_| on_intent.call(SettingsIntent::ReassignShortcut) }
                    }
                }
            }
            div { class: "settings-action-row",
                ActionButton { label: "Reset all", onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::ResetShortcuts)) }
            }
            details { class: "ui-base", summary { "Shortcut behavior" }
                p { "Synced across your devices. Single-letter bindings do not run in editable fields. Escape dismisses one active layer, respects unsaved drafts and never stops agents. Protected browser shortcuts are unavailable." }
            }
        }
    }
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_string())
        .unwrap_or_default()
}

#[component]
fn Users(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    let admin = data.role == Role::Admin;
    let mut query = use_signal(String::new);
    let mut selected = use_signal(|| None::<String>);
    let needle = query().trim().to_lowercase();
    let users: Vec<_> = data
        .users
        .iter()
        .filter(|user| needle.is_empty() || user.name.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    let rows: Vec<ListRow> = users
        .iter()
        .map(|user| ListRow {
            id: user.id.clone(),
            name: user.name.clone(),
            status: format!(
                "{} · {}",
                if user.role == Role::Admin {
                    "Admin"
                } else {
                    "Member"
                },
                user.status
            ),
            mark: initial(&user.name),
            ..Default::default()
        })
        .collect();
    let current = effective_selection(&rows, selected().as_deref());
    let user = current.and_then(|id| users.into_iter().find(|user| user.id == id));
    rsx! {
        section { id: "settings-access", class: section_class(&data, "access"),
            ListInspector { id: "settings-users", label: "Users", rows, selected: selected(), empty: "No matching users",
                on_select: move |id| selected.set(Some(id)),
                toolbar: rsx! {
                    input { class: "settings-input", r#type: "search", aria_label: "Search users", placeholder: "Search users",
                        value: query(), oninput: move |event| query.set(event.value()) }
                    if admin { ActionButton { label: "Create invitation link", onclick: move |_| on_intent.call(SettingsIntent::Invite) } }
                },
                inspector: rsx! {
                    if let Some(user) = user {
                        div { class: "settings-card-heading", h3 { "{user.name}" } span { class: "settings-badge", "{user.status}" } }
                        div { class: "settings-action-row",
                            if admin {
                                select { class: "ui-select", aria_label: format!("{} role", user.name),
                                    value: if user.role == Role::Admin { "admin" } else { "member" }, disabled: user.last_admin,
                                    onchange: { let id = user.id.clone(); move |event: FormEvent| on_intent.call(SettingsIntent::UserRole(id.clone(), if event.value() == "admin" { Role::Admin } else { Role::Member })) },
                                    option { value: "admin", "Admin" } option { value: "member", "Member" }
                                }
                                if user.last_admin { span { class: "ui-secondary", "Last admin" } }
                                ActionButton { label: "Issue password-reset link", onclick: { let id = user.id.clone(); move |_| on_intent.call(SettingsIntent::ResetPassword(id.clone())) } }
                                ActionButton { label: "Revoke access", tone: ButtonTone::Danger, disabled: user.last_admin,
                                    onclick: { let id = user.id.clone(); move |_| on_intent.call(SettingsIntent::RevokeUser(id.clone())) } }
                            } else { span { class: "ui-secondary", if user.role == Role::Admin { "Admin" } else { "Member" } } }
                        }
                    }
                },
            }
            if admin {
                if let Some(invitation) = data.invitation.clone() {
                    div { class: "settings-card", label { r#for: "settings-invitation", "Single-use link · Expires in 24 hours" }
                        input { id: "settings-invitation", class: "settings-input settings-mono", value: invitation, readonly: true }
                    }
                }
                details { class: "ui-base", summary { "Admission & recovery" }
                    p { "Invitation or provisioning only, including SSO. Password reset ends existing sessions, preserving identity and history. Without email delivery, an admin can issue a single-use reset link. Sole-admin recovery uses the deployment operator path." }
                }
            }
        }
    }
}

#[component]
fn Models(
    data: SettingsData,
    on_intent: EventHandler<SettingsIntent>,
    capabilities: SettingsCapabilities,
) -> Element {
    let readonly = data.readonly();
    let provider = data.form(FormId::Provider);
    let tier = data.form(FormId::Tier);
    let model = data.form(FormId::Model);
    rsx! {
        if capabilities.allows_form(FormId::Provider) { section { id: "settings-provider", class: section_class(&data, "provider"),
            h3 { "Provider connections" }
            for connection in data.providers.clone() {
                div { class: "settings-card",
                    div { class: "settings-card-heading", strong { "{connection.name}" } span { class: "settings-badge", "{connection.status}" } }
                    dl { class: "settings-facts",
                        dt { "Reachability" } dd { "{connection.reachability}" }
                        dt { "Authentication" } dd { "{connection.authentication}" }
                        dt { "Model discovery" } dd { "{connection.discovery}" }
                        dt { "Credentials" } dd { "{connection.credential_source}" }
                    }
                    for configuration in connection.configurations { p { class: "ui-secondary", "{configuration}" } }
                    if !readonly {
                        div { class: "settings-action-row",
                            ActionButton { label: "Configure", onclick: { let id = connection.id.clone(); move |_| on_intent.call(SettingsIntent::SelectProvider(id.clone())) } }
                            ActionButton { label: "Check connection", onclick: { let id = connection.id.clone(); move |_| on_intent.call(SettingsIntent::CheckProvider(id.clone())) } }
                            ActionButton { label: "Refresh models", onclick: { let id = connection.id.clone(); move |_| on_intent.call(SettingsIntent::RefreshModels(id.clone())) } }
                            ActionButton { label: "Remove", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::RemoveProvider)) }
                        }
                    }
                    details { class: "ui-base", summary { "Linked uses" } p { "{connection.impact}" } }
                }
            }
            if !readonly && capabilities.inventory_create {
                ActionButton { label: "Add provider", disabled: provider.state.is_busy(), onclick: move |_| on_intent.call(SettingsIntent::AddProvider) }
                details { class: "settings-card", open: provider.dirty(),
                    summary { "Connection settings" }
                    TextField { id: FormId::Provider, draft: provider.clone(), name: "name", label: "Connection name", on_intent }
                    ChoiceField { id: FormId::Provider, draft: provider.clone(), name: "kind", label: "Connection type",
                        options: options(&["Custom endpoint", "Local / private server", "Supported adapter"]), on_intent }
                    TextField { id: FormId::Provider, draft: provider.clone(), name: "endpoint", label: "Backend-reachable endpoint", on_intent }
                    ChoiceField { id: FormId::Provider, draft: provider.clone(), name: "auth", label: "Authentication",
                        options: options(&["Keyless", "Protected credential", "Deployment-eligible subscription sign-in"]), on_intent }
                    ActionButton { label: "Set / replace credential", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest("Provider credential".into())) }
                    ChoiceField { id: FormId::Provider, draft: provider.clone(), name: "replacement", label: "Credential replacement",
                        options: options(&["Verify before replacement", "Apply unverified · auth check unsupported"]), on_intent }
                    p { class: "settings-caption", "Failed authentication retains the previous credential." }
                    FormFooter { id: FormId::Provider, draft: provider.clone(), on_intent }
                }
            }
        }
        }
        if capabilities.allows_form(FormId::Tier) { section { id: "settings-tier", class: section_class(&data, "tier"),
            h3 { "Tiers" }
            div { class: "settings-action-row",
                label { r#for: "settings-tier-selection", "Tier" }
                select { id: "settings-tier-selection", class: "ui-select", value: tier.value("id"),
                    onchange: move |event| on_intent.call(SettingsIntent::SelectTier(event.value())),
                    for (id, name) in data.tiers.clone() { option { value: id, "{name}" } }
                }
                if !readonly && capabilities.inventory_create { ActionButton { label: "Add tier", onclick: move |_| on_intent.call(SettingsIntent::AddTier) } }
            }
            if capabilities.tier_metadata {
            TextField { id: FormId::Tier, draft: tier.clone(), name: "name", label: "Name", readonly, on_intent }
            TextField { id: FormId::Tier, draft: tier.clone(), name: "description", label: "Description", readonly, on_intent }
            }
            ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "configuration", label: "Model configuration",
                options: data.configurations.clone(), readonly, on_intent }
            ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "effort", label: "Reasoning effort",
                options: data.model_efforts.iter().map(|value| (value.clone(), value.clone())).collect(), readonly, on_intent }
            ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "default", label: "Canvas default tier", options: data.tiers.clone(), readonly, on_intent }
            if capabilities.tier_fallback {
            ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "canvas-fallback", label: "Canvas default fallback",
                options: { let mut values = vec![("None".into(), "None".into())]; values.extend(data.tiers.clone()); values }, readonly, on_intent }
            ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "fallback", label: "Tier fallback",
                options: options(&["Inherit Canvas default", "Choose tier", "Disable fallback"]), readonly, on_intent }
            if tier.value("fallback") == "Choose tier" {
                ChoiceField { id: FormId::Tier, draft: tier.clone(), name: "fallback-tier", label: "Fallback tier", options: data.tiers.clone(), readonly, on_intent }
            }
            }
            FormFooter { id: FormId::Tier, draft: tier.clone(), readonly, on_intent }
            if !readonly && capabilities.inventory_create { ActionButton { label: "Delete tier…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::DeleteTier)) } }
            if capabilities.tier_fallback { details { class: "ui-base", summary { "Selection & fallback" }
                p { "Edits apply on the next model request. Canvas-default agents follow the current default; explicit assignments stay linked. Temporary or API refusal errors: three total attempts, then one configured fallback. Missing credentials and invalid models block without fallback. Successful model replies are delivered as-is. The next request starts at the original tier." }
                p { "Explicit agent effort overrides tier effort; Off is explicit. Direct-model mode remains in agent configuration, with Inherit Canvas default / Choose tier / Disable fallback." }
            }
        } }
        }
        if capabilities.allows_form(FormId::Model) { section { id: "settings-context", class: section_class(&data, "context"),
            h3 { "Reusable model configuration" }
            TextField { id: FormId::Model, draft: model.clone(), name: "name", label: "Configuration name", readonly, on_intent }
            TextField { id: FormId::Model, draft: model.clone(), name: "model", label: "Model ID · manual entry", readonly, on_intent }
            details { class: "ui-base", summary { "Advanced provider options" }
                TextField { id: FormId::Model, draft: model.clone(), name: "options", label: "Provider options", multiline: true, readonly, on_intent }
                p { "Cannot override credentials, model ID or reasoning effort." }
            }
            h3 { "Context & compaction" }
            for (key, label, effective) in [
                ("budget", "Context budget (tokens)", model.value("budget-effective")),
                ("threshold", "Compaction threshold (tokens)", model.value("threshold-effective")),
                ("retention", "Recent-history retention (%)", model.value("retention-effective")),
            ] {
                TextField { id: FormId::Model, draft: model.clone(), name: key, label, readonly, on_intent }
                span { class: "settings-caption", "Effective: {effective} · " {model.value(&format!("{key}-source"))} }
            }
            span { class: "settings-caption", "Empty override inherits. Provider-reported maximum: " {model.value("reported-limit")} }
            if !readonly { ActionButton { label: "Reset context to inherit", disabled: model.state.is_busy(), onclick: move |_| on_intent.call(SettingsIntent::ResetContextOverrides) } }
            FormFooter { id: FormId::Model, draft: model.clone(), readonly, on_intent }
            details { class: "ui-base", summary { "Budget & history details" }
                p { "Budget includes instructions, tool schemas, history and output headroom. Reset overrides to inherit; it does not delete history. Compaction retains a summary and recent tail, with an older-detail-removed marker. Discarded detail has no view-original action." }
            }
        } }
    }
}

#[component]
fn Instructions(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    let draft = data.form(FormId::Instructions);
    rsx! {
        section { id: "settings-guidance", class: section_class(&data, "guidance"),
            StagedTextEditor { id: "settings-canvas-guidance", label: "Canvas addendum",
                description: "Adds shared guidance to Saturn’s base instructions.",
                value: draft.value("text"), dirty: draft.dirty(), state: draft.state.clone(), readonly: data.readonly(),
                on_input: move |value| on_intent.call(SettingsIntent::Edit(FormId::Instructions, "text".into(), value)),
                on_apply: move |_| on_intent.call(SettingsIntent::Apply(FormId::Instructions)),
                on_reset: move |_| on_intent.call(SettingsIntent::Reset(FormId::Instructions)),
            }
            if draft.state == EditorState::Conflict {
                ActionButton { label: "Load saved version", onclick: move |_| on_intent.call(SettingsIntent::Reload(FormId::Instructions)) }
            }
            details { class: "ui-base", summary { "Base instructions · Read only" } pre { "{data.base_instructions}" } }
        }
    }
}

#[component]
fn Connections(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    let readonly = data.readonly();
    let search = data.form(FormId::Search);
    let github = data.form(FormId::Github);
    rsx! {
        section { id: "settings-search", class: section_class(&data, "search"),
            h3 { "Shared web search" }
            ChoiceField { id: FormId::Search, draft: search.clone(), name: "primary", label: "Primary", options: options(&["Off", "Tavily", "Exa"]), readonly, on_intent }
            ChoiceField { id: FormId::Search, draft: search.clone(), name: "fallback", label: "Fallback", options: options(&["None", "Tavily", "Exa"]), readonly, on_intent }
            for (service, status, source) in data.search_credentials.clone() {
                div { class: "ui-setting-row", span { "{service}" } span { class: "settings-badge", "{status} · {source}" }
                    if !readonly {
                        ActionButton { label: "Set key", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest(format!("{service} key"))) }
                    }
                }
            }
            if !readonly { ActionButton { label: "Remove stored key…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::RemoveSearchKey)) } }
            FormFooter { id: FormId::Search, draft: search.clone(), readonly, on_intent }
            details { class: "ui-base", summary { "Effective configuration" }
                p { "No key values are returned. Sources distinguish Saturn-stored and deployment-supplied credentials. Off retains keys and disables fallback. Three attempts with short exponential waits, then one configured fallback; missing or rejected credentials block without fallback." }
            }
        }
        section { id: "settings-github", class: section_class(&data, "github"),
            h3 { "GitHub" }
            ChoiceField { id: FormId::Github, draft: github.clone(), name: "mode", label: "Mode", options: options(&["Off", "App", "PAT"]), readonly, on_intent }
            span { class: "settings-badge", {github.value("status")} }
            if github.value("mode") == "App" {
                ChoiceField { id: FormId::Github, draft: github.clone(), name: "owner", label: "Ownership", options: options(&["Personal", "Organization"]), readonly, on_intent }
                TextField { id: FormId::Github, draft: github.clone(), name: "installation", label: "Installation", readonly, on_intent }
                ChoiceField { id: FormId::Github, draft: github.clone(), name: "pool", label: "Repository pool",
                    options: options(&["Choose explicitly", "All installed repositories", "Selected subset"]), readonly, on_intent }
                if github.value("pool") == "Selected subset" {
                    TextField { id: FormId::Github, draft: github.clone(), name: "repositories", label: "Selected repositories · empty means none", multiline: true, readonly, on_intent }
                }
                if !readonly { ActionButton { label: "Configure App", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest("GitHub App setup".into())) } }
            }
            if github.value("mode") == "PAT" {
                p { class: "settings-caption", "The token’s permissions apply, not the App repository pool." }
                if !readonly { ActionButton { label: "Set / replace PAT", onclick: move |_| on_intent.call(SettingsIntent::ProtectedRequest("GitHub PAT · Authenticated check".into())) } }
            }
            FormFooter { id: FormId::Github, draft: github.clone(), readonly, on_intent }
            details { class: "ui-base", summary { "Extra repository grants" }
                if data.repository_grants.is_empty() { p { "No extra repository grants" } }
                for (id, agent, repository) in data.repository_grants.clone() {
                    div { class: "ui-setting-row", span { "{repository} · {agent}" }
                        if !readonly { ActionButton { label: "Revoke grant", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::RevokeRepository(id.clone())) } }
                    }
                }
            }
            if !readonly {
                details { class: "ui-base", summary { "Disable & remove" }
                    div { class: "settings-action-row",
                        ActionButton { label: "Remove stored PAT…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::RemovePat)) }
                        ActionButton { label: "Forget App registration…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::ForgetApp)) }
                        ActionButton { label: "Uninstall GitHub installation…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::UninstallApp)) }
                    }
                }
            }
        }
        section { id: "settings-hosts", class: section_class(&data, "hosts"),
            h3 { "Private-host access" }
            if data.hosts.is_empty() { p { class: "ui-secondary", "No private-host grants" } }
            for grant in data.hosts.clone() {
                div { class: "settings-card",
                    div { class: "settings-card-heading", strong { "{grant.host}" } span { "{grant.agent_name}" } }
                    dl { class: "settings-facts",
                        dt { "Approved addresses" } dd { {grant.addresses.join(", ")} }
                        dt { "Approved" } dd { "{grant.approved_at}" }
                    }
                    if !readonly {
                        ActionButton { label: "Revoke host for this agent", tone: ButtonTone::Danger,
                            onclick: move |_| on_intent.call(SettingsIntent::RevokeHost(grant.host.clone(), grant.agent_id.clone())) }
                    }
                }
            }
            details { class: "ui-base", summary { "Grant scope" }
                p { "Grants originate from agent approval requests. Host + agent + approved IP addresses; requests may include writes. Revocation affects subsequent requests, not running ones. Loopback and cloud metadata are unapprovable." }
            }
        }
    }
}

#[component]
fn Runtime(data: SettingsData, on_intent: EventHandler<SettingsIntent>) -> Element {
    let readonly = data.readonly();
    rsx! {
        section { id: "settings-execution", class: section_class(&data, "execution"),
            h3 { "Execution" }
            div { class: "ui-setting-row", span { "Dispatch" } span { class: "settings-badge", if data.paused { "Paused" } else { "Running" } }
                if !readonly {
                    ActionButton { label: if data.paused { "Resume" } else { "Pause" },
                        onclick: move |_| on_intent.call(SettingsIntent::Pause(!data.paused)) }
                }
            }
            div { class: "settings-field settings-choice",
                label { r#for: "settings-concurrency", "Concurrent turns" }
                input { id: "settings-concurrency", class: "settings-input settings-number", r#type: "number", min: "1",
                    value: data.concurrency.clone(), readonly,
                    onchange: move |event| on_intent.call(SettingsIntent::Concurrency(event.value())) }
            }
            details { class: "ui-base", summary { "Concurrency details" }
                p { "Human-priority messages retain the current concurrency exception. Lowering the cap does not stop active work. Pause survives restart; running turns may finish." }
            }
            if !readonly {
                div { class: "settings-action-row",
                    ActionButton { label: "Stop all…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::StopAll)) }
                    ActionButton { label: "Clear pending messages…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::ClearPending)) }
                }
            }
        }
        section { id: "settings-backup", class: section_class(&data, "backup"),
            h3 { "Canvas backup" }
            if readonly { span { class: "ui-secondary", "Administrator access required" } }
            else {
                div { class: "settings-action-row",
                    ActionButton { label: "Export Canvas", onclick: move |_| on_intent.call(SettingsIntent::Export) }
                    ActionButton { label: "Restore Canvas…", tone: ButtonTone::Danger, onclick: move |_| on_intent.call(SettingsIntent::Danger(DangerKind::RestoreCanvas)) }
                }
            }
        }
        section { id: "settings-cleanup", class: section_class(&data, "cleanup"),
            h3 { "Workspace cleanup" }
            ToggleField { id: "settings-cleanup-enabled", label: "Clean up idle workspaces", checked: data.cleanup, disabled: readonly,
                onchange: move |value| on_intent.call(SettingsIntent::Cleanup(value)) }
            div { class: "settings-field settings-choice",
                label { r#for: "settings-cleanup-days", "After idle days" }
                input { id: "settings-cleanup-days", class: "settings-input settings-number", r#type: "number", min: "1", readonly,
                    disabled: !data.cleanup, value: data.cleanup_days.clone(),
                    onchange: move |event| on_intent.call(SettingsIntent::CleanupDays(event.value())) }
            }
            details { class: "ui-base", summary { "Protection & retention" }
                p { "Agents keep their identity and retained history. Human-created workspaces start kept; any Canvas member can Keep a workspace in the agent inspector. Active work, queues, callbacks and enabled automation targets prevent cleanup. Ending the last protection starts a fresh cleanup period. Next use recreates an empty workspace and notifies the agent." }
            }
        }
        section { id: "settings-deleted", class: section_class(&data, "deleted"),
            h3 { "Recently deleted" }
            if data.deleted_agents.is_empty() { span { class: "ui-secondary", "No recently deleted agents" } }
            for (id, label) in data.deleted_agents.clone() {
                div { class: "ui-setting-row", span { "{label}" }
                    if !readonly { ActionButton { label: "Restore spawn tree", onclick: move |_| on_intent.call(SettingsIntent::Recover(id.clone())) } }
                }
            }
            details { class: "ui-base", summary { "Recovery window · 90 days" }
                p { "Restore identities, retained history and existing files. Work stays stopped and ended Asks do not reopen. After 90 days agents and workspaces are permanently removed. Automation restoration is not included." }
            }
        }
        section { id: "settings-diagnostics", class: section_class(&data, "diagnostics"),
            h3 { "Diagnostics" }
            div { class: "ui-setting-row", span { "Live updates · This browser" } span { class: "settings-badge", "{data.browser_connection}" } }
            details { class: "ui-base", summary { "RTK reduction estimate" }
                if let Some(estimate) = data.rtk_estimate.clone() { p { "{estimate} · Estimate, not provider billing" } }
                else { p { "Unavailable" } }
            }
        }
    }
}

#[component]
pub fn InventoryView(
    data: SettingsData,
    show_associations: bool,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
    /// Primary add action rendered after search in the toolbar.
    #[props(default)]
    toolbar_extra: Option<Element>,
    /// Extra inspector controls for the shown item id (e.g. delete).
    #[props(default)]
    item_actions: Option<Callback<String, Element>>,
    /// Controls beside the shown item's kind badge, at the top of the inspector.
    #[props(default)]
    header_actions: Option<Callback<String, Element>>,
    /// Show the editor action as "Edit" in the heading instead of at the end.
    #[props(default)]
    editor_in_header: bool,
    /// Omit the kind badge where the category already says it (one kind).
    #[props(default)]
    hide_kind_badge: bool,
    /// Search and filters on one line; each filter names itself in its select.
    #[props(default)]
    compact_toolbar: bool,
) -> Element {
    let Some(mut inventory) = data.inventory().cloned() else {
        return rsx! { p { "Not available on this backend" } };
    };
    // Missing association metadata is unknown, not an empty membership set.
    if !show_associations {
        inventory.association.clear();
    }
    match &inventory.state {
        LoadState::Loading => return rsx! { p { role: "status", "Loading inventory…" } },
        LoadState::Failed(error) => {
            return rsx! {
                p { class: "ui-error", role: "alert", "{error}" }
                ActionButton { label: "Retry", onclick: move |_| on_intent.call(SettingsIntent::RetryLoad) }
            }
        }
        LoadState::Unavailable => {
            return rsx! { p { class: "ui-secondary", "Not available on this backend" } }
        }
        LoadState::Ready => (),
    }
    let status_label = |status: &str| {
        if inventory.category == Category::Integrations {
            integration_status_label(status)
        } else {
            status.to_owned()
        }
    };
    let filtered = inventory.filtered();
    let unique = |field: fn(&InventoryItem) -> String| -> Vec<(String, String)> {
        let mut values = inventory.items.iter().map(field).collect::<Vec<_>>();
        values.sort();
        values.dedup();
        values
            .into_iter()
            .map(|value| (value.clone(), value))
            .collect()
    };
    let mut associations = vec![("unattached".into(), "Unattached".into())];
    for item in &inventory.items {
        for association in &item.agents {
            if !associations.contains(association) {
                associations.push(association.clone());
            }
        }
    }
    let rows: Vec<ListRow> = filtered
        .iter()
        .map(|item| ListRow {
            id: item.id.clone(),
            name: item.name.clone(),
            status: if show_associations {
                format!(
                    "{} · {} · {}",
                    item.kind,
                    status_label(&item.status),
                    if item.agents.is_empty() {
                        "Unattached".to_string()
                    } else {
                        format!("{} agent(s)", item.agents.len())
                    }
                )
            } else {
                format!("{} · {}", item.kind, status_label(&item.status))
            },
            mark: initial(&item.kind),
            ..Default::default()
        })
        .collect();
    let current = effective_selection(&rows, inventory.selected.as_deref());
    let item = current.and_then(|id| filtered.iter().find(|item| item.id == id).cloned());
    let request = item.as_ref().and_then(|item| {
        item.editor.map(|kind| EditorRequest {
            kind,
            item_id: item.id.clone(),
            agent_id: if kind == EditorKind::Skill {
                None
            } else {
                item.agents.first().map(|(id, _)| id.clone())
            },
        })
    });
    let editor_label = |request: &EditorRequest| {
        if request.kind == EditorKind::Skill {
            "Open shared skill editor"
        } else {
            "Open shared editor"
        }
    };
    let header_editor = request.clone().filter(|_| editor_in_header);
    let footer_editor = request.filter(|_| !editor_in_header);
    let controls = if compact_toolbar {
        "settings-inventory-controls settings-inventory-oneline"
    } else {
        "settings-inventory-controls"
    };
    let empty = if inventory.items.is_empty() {
        "No saved definitions"
    } else {
        "No matching definitions"
    };
    rsx! {
        ListInspector { id: "settings-inventory", label: "Definitions", rows, selected: inventory.selected.clone(), empty,
            on_select: move |id| on_intent.call(SettingsIntent::InventorySelect(Some(id))),
            toolbar: rsx! {
                label { class: "settings-sr-only", r#for: "settings-inventory-search", "Search this inventory" }
                input { id: "settings-inventory-search", class: "settings-input", r#type: "search", placeholder: "Search", value: inventory.query,
                    oninput: move |event| on_intent.call(SettingsIntent::InventorySearch(event.value())) }
                {toolbar_extra}
                div { class: controls,
                    InventoryFilter { name: "kind", label: "Kind", compact: compact_toolbar, value: inventory.kind, options: unique(|item| item.kind.clone()), on_intent }
                    if show_associations {
                        InventoryFilter { name: "association", label: "Agent", compact: compact_toolbar, value: inventory.association, options: associations, on_intent }
                    }
                    InventoryFilter { name: "origin", label: "Origin", compact: compact_toolbar, value: inventory.origin, options: unique(|item| item.origin.clone()), on_intent }
                    InventoryFilter { name: "status", label: "Status", compact: compact_toolbar, value: inventory.status, options: unique(|item| item.status.clone()).into_iter().map(|(value, _)| { let label = status_label(&value); (value, label) }).collect::<Vec<_>>(), on_intent }
                }
            },
            inspector: rsx! {
                if let Some(item) = item {
                    section { class: "settings-inventory-detail",
                        div { class: "settings-card-heading", h3 { "{item.name}" }
                            if header_editor.is_some() || header_actions.is_some() {
                                div { class: "settings-card-actions",
                                    if !hide_kind_badge { span { class: "settings-badge", "{item.kind}" } }
                                    if let Some(request) = header_editor {
                                        ActionButton { label: "Edit", aria_label: editor_label(&request).to_string(),
                                            onclick: move |_| on_editor_request.call(request.clone()) }
                                    }
                                    if let Some(actions) = header_actions { {actions.call(item.id.clone())} }
                                }
                            } else if !hide_kind_badge {
                                span { class: "settings-badge", "{item.kind}" }
                            }
                        }
                        p { "{item.description}" }
                        dl { class: "settings-facts",
                            dt { "Status" } dd { {status_label(&item.status)} }
                            dt { "Creator / origin" } dd { "{item.origin}" }
                            if show_associations {
                                dt { "Agents" } dd { if item.agents.is_empty() { "Unattached" } else { {item.agents.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")} } }
                            }
                            for (label, value) in item.details { dt { "{label}" } dd { "{value}" } }
                        }
                        if let Some(instructions) = item.instructions {
                            details { class: "ui-base", open: true, summary { "Instructions · Read only" } pre { "{instructions}" } }
                        }
                        for (name, content) in item.files {
                            details { class: "ui-base", summary { "{name}" } pre { "{content}" } }
                        }
                        if !item.modification_route.is_empty() {
                            h3 { "How to modify" }
                            p { class: "ui-secondary", "{item.modification_route}" }
                        }
                        if let Some(request) = footer_editor {
                            ActionButton { label: editor_label(&request),
                                onclick: move |_| on_editor_request.call(request.clone()) }
                        }
                        if let Some(actions) = item_actions { {actions.call(item.id.clone())} }
                    }
                }
            },
        }
    }
}

#[component]
fn InventoryFilter(
    name: String,
    label: String,
    compact: bool,
    value: String,
    options: Vec<(String, String)>,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let all = if compact { label.clone() } else { "All".into() };
    rsx! {
        label { class: "settings-filter",
            if compact { span { class: "settings-sr-only", "{label}" } } else { "{label}" }
            select { class: "ui-select", value, onchange: move |event| on_intent.call(SettingsIntent::InventoryFilter(name.clone(), event.value())),
                option { value: "", "{all}" }
                for (value, label) in options { option { value, "{label}" } }
            }
        }
    }
}

#[component]
fn ConfirmationView(
    confirmation: Confirmation,
    on_intent: EventHandler<SettingsIntent>,
) -> Element {
    let kind = confirmation.kind;
    let blocked = !confirmation.acknowledged
        || (kind.needs_replacement()
            && !confirmation
                .replacements
                .iter()
                .any(|(value, _)| value == &confirmation.replacement))
        || (kind == DangerKind::RestoreCanvas && !confirmation.validated);
    rsx! {
        DialogFrame { id: "settings-confirmation", title: kind.title(), class: "settings-lane settings-small-dialog",
            on_close: move |_| on_intent.call(SettingsIntent::CancelDanger),
            div { class: "settings-dialog-body",
                p { "{kind.detail()}" }
                if let Some(error) = confirmation.error { p { class: "ui-error", role: "alert", "{error}" } }
                if let Some(notice) = confirmation.notice { p { role: "status", "{notice}" } }
                if kind == DangerKind::RestoreCanvas {
                    div { class: "ui-setting-row", span { "Archive" } span { class: "ui-value", "{confirmation.archive}" }
                        ActionButton { label: "Choose archive", onclick: move |_| on_intent.call(SettingsIntent::ChooseArchive) }
                    }
                    div { class: "settings-action-row",
                        ActionButton { label: "Validate archive", onclick: move |_| on_intent.call(SettingsIntent::ValidateArchive) }
                        ActionButton { label: "Export current Canvas", onclick: move |_| on_intent.call(SettingsIntent::Export) }
                    }
                    p { role: "status", if confirmation.validated { "Archive validated" } else { "Not validated" } }
                }
                if kind.needs_replacement() && confirmation.replacements.is_empty() { p { class: "ui-error", "No compatible replacement available. Keep the existing connection." } }
                if kind.needs_replacement() {
                    label { class: "settings-field", "Replacement / resulting mode"
                        select { class: "ui-select", value: confirmation.replacement,
                            onchange: move |event| on_intent.call(SettingsIntent::Replacement(event.value())),
                            option { value: "", "Choose explicitly" }
                            for (value, label) in confirmation.replacements {
                                option { value, "{label}" }
                            }
                        }
                    }
                }
                ToggleField { id: "settings-confirm-impact", label: "I confirm this impact", checked: confirmation.acknowledged,
                    onchange: move |value| on_intent.call(SettingsIntent::Acknowledge(value)) }
                div { class: "settings-action-row",
                    ActionButton { label: "Cancel", onclick: move |_| on_intent.call(SettingsIntent::CancelDanger) }
                    ActionButton { label: "Confirm", tone: ButtonTone::Danger, disabled: blocked, onclick: move |_| on_intent.call(SettingsIntent::ConfirmDanger) }
                }
            }
        }
    }
}
