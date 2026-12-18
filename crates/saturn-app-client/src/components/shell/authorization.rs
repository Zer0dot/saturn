use crate::models::{AgentStatus, CurrentUserState, GraphState, UiState};
use crate::net::api::{self, AuthorizationContext as Context, AuthorizationView as View};
use dioxus::prelude::*;
use saturn_app_client::ui::Disclosure;
use serde_json::{json, Value};

#[derive(Clone, PartialEq)]
struct Draft {
    global: Context,
    active: Context,
    prefilter: bool,
}

impl Draft {
    fn from_view(view: &View) -> Self {
        Self {
            global: view.global.clone(),
            active: view.active.clone(),
            prefilter: view.prefilter,
        }
    }

    // A pending save is always the explicit two-scope replacement action.
    fn edit(&self, stored: &View, conversation: Option<&str>) -> Option<Value> {
        if stored.pending && (conversation.is_none() || self.prefilter != stored.prefilter) {
            return None;
        }
        let replace = stored.blocked || stored.pending;
        let global = replace || self.global != stored.global;
        let active = conversation.is_some() && (replace || self.active != stored.active);
        if !global && !active && self.prefilter == stored.prefilter {
            return None;
        }
        let mut body = json!({"owner": stored.owner, "revision": stored.revision});
        if let Some(id) = conversation {
            body["conversation"] = json!(id);
        }
        if global {
            body["global"] = json!(self.global);
        }
        if active {
            body["active"] = json!(self.active);
        }
        if self.prefilter != stored.prefilter {
            body["prefilter"] = json!(self.prefilter);
        }
        Some(body)
    }

    fn scope(&mut self, global: bool) -> &mut Context {
        if global {
            &mut self.global
        } else {
            &mut self.active
        }
    }

    fn rows(&mut self, global: bool, restrictions: bool) -> &mut Vec<String> {
        let context = self.scope(global);
        if restrictions {
            &mut context.restrictions
        } else {
            &mut context.grants
        }
    }
}

#[component]
pub fn AuthorizationSettings() -> Element {
    let user = use_context::<Signal<CurrentUserState>>();
    let Some(id) = user.read().user.as_ref().map(|u| u.id.clone()) else {
        return rsx! {};
    };
    rsx! {
        Disclosure { id: "authorization-context", storage_key: "authorization-context", title: "Authorization context",
            summary: "Auto mode · grants and restrictions",
            for user in [id] { Conversations { key: "{user}" } }
        }
    }
}

#[component]
fn Conversations() -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();
    let mut agents: Vec<_> = graph
        .read()
        .nodes
        .values()
        .filter(|a| {
            !a.is_ephemeral() && a.status != AgentStatus::Terminated && !a.id.starts_with("local-")
        })
        .map(|a| (a.title.clone(), a.id.clone()))
        .collect();
    agents.sort();
    let mut selected = use_signal(|| {
        ui.peek()
            .selected_node
            .clone()
            .filter(|id| agents.iter().any(|(_, a)| a == id))
            .unwrap_or_default()
    });
    let conversation = selected();
    let mut reload = use_signal(|| 0_u32);
    let mut locked = use_signal(|| false);
    rsx! {
        div { class: "flex flex-col gap-3 text-xs min-w-0",
            label { "Conversation"
                select { class: "w-full px-2 py-1.5", disabled: locked(), value: conversation.clone(),
                    onchange: move |e| selected.set(e.value()),
                    option { value: "", "Global only" }
                    if !conversation.is_empty() && !agents.iter().any(|(_,a)| a == &conversation) {
                        option { value: conversation.clone(), "Unavailable · {conversation}" }
                    }
                    for (title,id) in agents {
                        option { key: "{id}", value: id.clone(), "{title} · {id}" }
                    }
                }
            }
            // A response cannot populate another conversation after a switch.
            for id in [conversation.clone()] {
                Loader { key: "{id}:{reload}", conversation: (!id.is_empty()).then_some(id.clone()),
                    locked, reload: move |_| { locked.set(false); reload += 1; } }
            }
        }
    }
}

const SESSION_CHANGED: &str = "Account changed. Refresh the page before editing authorization.";

fn belongs_to(view: &View, session: &CurrentUserState) -> bool {
    !view.owner.is_empty()
        && session
            .user
            .as_ref()
            .is_some_and(|user| user.id == view.owner)
}

#[component]
fn Loader(conversation: Option<String>, locked: Signal<bool>, reload: EventHandler<()>) -> Element {
    let session = use_context::<Signal<CurrentUserState>>();
    let id = conversation.clone();
    let result = use_resource(move || {
        let id = id.clone();
        async move { api::fetch_authorization(id.as_deref()).await }
    });
    match result() {
        None => rsx! { span { role: "status", "Loading authorization…" } },
        Some(Err(_)) => rsx! {
            span { role: "alert", "Could not load authorization context." }
            button { r#type: "button", class: "text-gold", onclick: move |_| reload.call(()), "Retry" }
        },
        Some(Ok(initial)) if !belongs_to(&initial, &session.read()) => rsx! {
            span { role: "alert", "{SESSION_CHANGED}" }
        },
        Some(Ok(initial)) => rsx! { Editor { initial, conversation, locked, reload } },
    }
}

#[component]
fn Editor(
    initial: View,
    conversation: Option<String>,
    mut locked: Signal<bool>,
    reload: EventHandler<()>,
) -> Element {
    let session = use_context::<Signal<CurrentUserState>>();
    let mut draft = use_signal(|| Draft::from_view(&initial));
    let mut stored = use_signal(|| initial);
    let mut saving = use_signal(|| false);
    let mut error = use_signal(|| None::<&str>);
    let view = stored.read();
    let dirty = *draft.read() != Draft::from_view(&view);
    let busy = saving();
    use_effect(use_reactive((&dirty, &busy), move |(dirty, busy)| {
        locked.set(dirty || busy)
    }));
    if !belongs_to(&view, &session.read()) {
        return rsx! { span { role: "alert", "{SESSION_CHANGED}" } };
    }
    let has_active = conversation.is_some();
    let replace = view.blocked || view.pending;
    let wait_for_task = view.pending && !has_active;
    let save = move |_| {
        let Some(body) = draft.peek().edit(&stored.peek(), conversation.as_deref()) else {
            return;
        };
        if saving() || !belongs_to(&stored.peek(), &session.peek()) {
            return;
        }
        saving.set(true);
        error.set(None);
        spawn(async move {
            match api::save_authorization(&body).await {
                Ok(next)
                    if next.owner == stored.peek().owner && belongs_to(&next, &session.peek()) =>
                {
                    draft.set(Draft::from_view(&next));
                    stored.set(next);
                }
                Ok(_) => error.set(Some(SESSION_CHANGED)),
                Err(e) => error.set(Some(match e.as_str() {
                    "save_authorization returned status 409" => {
                        "Authorization or account changed. Reload after pending updates finish."
                    }
                    "save_authorization returned status 400" => {
                        "Entries cannot be empty, oversized or contain credentials."
                    }
                    _ => "Could not confirm save. Reload to check the current context.",
                })),
            }
            saving.set(false);
        });
    };
    rsx! {
        if view.pending {
            p { role: "status", "Account updates pending. Reload when they finish, or "
                if has_active { "replace both scopes to cancel updates only for this conversation." }
                else { "select a conversation to replace both scopes." }
            }
        }
        if view.blocked {
            p { role: "alert", class: "text-red-400", "Stored grants are not in use because an authorization update could not be verified. Review the displayed grants and restrictions before replacing them. Tool approval rules still apply." }
        }
        fieldset { class: "flex flex-col gap-3 min-w-0", disabled: busy,
            fieldset { class: "min-w-0", disabled: wait_for_task,
                ContextEditor { global: true, draft }
            }
            if has_active { ContextEditor { global: false, draft } }
            label { class: "flex gap-2 items-center",
                input { r#type: "checkbox", disabled: view.pending, checked: draft.read().prefilter, onchange: move |e| draft.write().prefilter = e.checked() }
                "Let Jev decide when to run the authorization scout"
            }
            if let Some(message) = error() { p { role: "alert", class: "text-red-400", "{message}" } }
            div { class: "flex flex-wrap items-center gap-3",
                button { r#type: "button", class: "text-bg bg-gold px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    disabled: (!dirty && !replace) || wait_for_task, onclick: save,
                    if busy { "Saving…" } else if view.pending { "Replace both scopes" } else if replace { "Replace displayed contexts" } else { "Save authorization" }
                }
                button { r#type: "button", class: "text-gold", onclick: move |_| reload.call(()),
                    if dirty { "Discard and reload" } else { "Reload authorization" }
                }
            }
        }
        details {
            summary { class: "cursor-pointer", "History ({view.history.len()})" }
            ol { class: "flex flex-col gap-2 mt-2", style: "overflow-wrap:anywhere",
                for row in &view.history {
                    li {
                        span { class: "text-mute", if row.global { "Global" } else { "Conversation" } " · {row.kind} · Source: {row.source}" }
                        p { class: "whitespace-pre-wrap", "{row.text}" }
                    }
                }
            }
        }
    }
}

#[component]
fn ContextEditor(global: bool, mut draft: Signal<Draft>) -> Element {
    let title = if global { "Global" } else { "Active task" };
    let mut data = draft();
    rsx! {
        fieldset { class: "min-w-0 flex flex-col gap-2",
            legend { class: "font-medium", "{title}" }
            if global { p { class: "text-mute", "Only Settings can grant permanent access. Models may see these entries; omit secrets." } }
            for restrictions in [false, true] {
                {
                    let label = if restrictions { "Restriction" } else { "Grant" };
                    rsx! {
                        div { class: "flex items-center justify-between",
                            span { "{label}s" }
                            button { r#type: "button", class: "text-gold", onclick: move |_| draft.write().rows(global, restrictions).push(String::new()), "+ Add {label}" }
                        }
                        for (index,text) in data.rows(global,restrictions).iter().enumerate() {
                            div { class: "flex items-center gap-2",
                                textarea { class: "flex-1 min-w-0 px-2 py-1.5", aria_label: "{title} {label} {index+1}", rows: "2", value: text.clone(),
                                    oninput: move |e| draft.write().rows(global,restrictions)[index] = e.value() }
                                button { r#type: "button", class: "text-gold", onclick: move |_| { draft.write().rows(global,restrictions).remove(index); },
                                    if restrictions { "Remove" } else { "Revoke" }
                                }
                            }
                        }
                    }
                }
            }
            button { r#type: "button", class: "self-start text-gold", onclick: move |_| *draft.write().scope(global) = Context::default(), "Reset {title}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> View {
        serde_json::from_value(json!({
            "owner":"alice", "revision": 17,
            "global": {"grants":["build"],"restrictions":["no release"]},
            "active": {"grants":["one\nmultiline grant"],"restrictions":["no push"]},
            "prefilter":false, "blocked":false, "pending":false,
            "history":[{"source":"message:7","text":"no push","kind":"restriction","global":false}]
        }))
        .unwrap()
    }

    fn session(id: &str) -> CurrentUserState {
        CurrentUserState {
            user: Some(crate::models::User {
                id: id.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn account_switch_hides_other_users_context_and_history() {
        let mut dom = VirtualDom::new(|| {
            use_context_provider(|| Signal::new(session("bob")));
            let locked = use_signal(|| false);
            rsx! { Editor { initial: snapshot(), conversation: "agent".to_string(), locked, reload: |_| {} } }
        });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains(SESSION_CHANGED));
        assert!(!html.contains("message:7"));
        assert!(!html.contains("textarea"));
        assert!(!belongs_to(&snapshot(), &CurrentUserState::default()));
    }

    #[test]
    fn conversation_editor_shows_active_rules_and_history_provenance() {
        let mut dom = VirtualDom::new(|| {
            use_context_provider(|| Signal::new(session("alice")));
            let locked = use_signal(|| false);
            rsx! { Editor { initial: snapshot(), conversation: "agent".to_string(), locked, reload: |_| {} } }
        });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Active task Grant 1"));
        assert!(html.contains("Global Restriction 1"));
        assert!(html.contains("Source: message:7"));
        assert!(html.contains("no push"));
    }

    #[test]
    fn revocation_preserves_restrictions_and_does_not_reauthorize_global_grants() {
        let stored = snapshot();
        let mut draft = Draft::from_view(&stored);
        assert_eq!(draft.edit(&stored, Some("agent")), None);
        draft.rows(false, false).remove(0);
        assert_eq!(
            draft.edit(&stored, Some("agent")),
            Some(json!({
                "owner":"alice","revision":17,"conversation":"agent","active":{"grants":[],"restrictions":["no push"]}
            }))
        );
        assert_eq!(draft.edit(&stored, None), None);
        *draft.scope(true) = Context::default();
        assert_eq!(
            draft.edit(&stored, None),
            Some(json!({"owner":"alice","revision":17,"global":{"grants":[],"restrictions":[]}}))
        );
    }

    #[test]
    fn pending_updates_require_explicit_dual_replacement_and_never_a_prefilter_toggle() {
        let mut stored = snapshot();
        stored.pending = true;
        let mut draft = Draft::from_view(&stored);
        assert_eq!(draft.edit(&stored, None), None);
        assert_eq!(
            draft.edit(&stored, Some("agent")),
            Some(json!({
                "owner":"alice", "revision":17, "conversation":"agent",
                "global":stored.global, "active":stored.active
            }))
        );
        draft.prefilter = true;
        assert_eq!(draft.edit(&stored, Some("agent")), None);
        assert_eq!(draft.edit(&stored, None), None);
        draft.prefilter = false;
        draft.global.grants.clear();
        assert_eq!(draft.edit(&stored, None), None);
        assert_eq!(
            draft.edit(&stored, Some("agent")),
            Some(json!({
                "owner":"alice", "revision":17, "conversation":"agent",
                "global":draft.global, "active":stored.active
            }))
        );
    }

    #[test]
    fn prefilter_changes_alone_unless_recovering_blocked_contexts() {
        let mut stored = snapshot();
        let mut draft = Draft::from_view(&stored);
        draft.prefilter = true;
        assert_eq!(
            draft.edit(&stored, None),
            Some(json!({"owner":"alice","revision":17,"prefilter":true}))
        );
        stored.blocked = true;
        assert_eq!(
            draft.edit(&stored, Some("agent")),
            Some(json!({
                "owner":"alice","revision":17,"conversation":"agent","global":stored.global,"active":stored.active,"prefilter":true
            }))
        );
    }

    proptest::proptest! {
        #[test]
        fn editing_an_active_restriction_preserves_grant_boundaries(text in ".{1,80}") {
            let stored = snapshot();
            let mut draft = Draft::from_view(&stored);
            draft.rows(false,true).push(text.clone());
            let body = draft.edit(&stored,Some("agent")).unwrap();
            let after: Context = serde_json::from_value(body["active"].clone()).unwrap();
            proptest::prop_assert_eq!(after.grants,stored.active.grants);
            proptest::prop_assert_eq!(after.restrictions,vec!["no push".to_string(),text]);
        }
    }
}
