use super::*;
use dioxus::dioxus_core::NoOpMutations;
use std::cell::{Cell, RefCell};

#[derive(Clone, Copy)]
pub(super) struct Controls {
    pub name: Signal<String>,
    pub url: Signal<String>,
    pub method: Signal<String>,
    pub headers: Signal<Vec<(String, String)>>,
    pub body: Signal<String>,
    pub auth: Signal<HttpAuthKind>,
    pub description: Signal<String>,
    pub save: EventHandler<()>,
}

#[derive(Debug, PartialEq)]
struct Create {
    agent: String,
    name: String,
    url: String,
    method: String,
    headers: HashMap<String, String>,
    body_schema: serde_json::Value,
    auth: HttpAuthKind,
    credential: Option<String>,
    tool_name: String,
    description: String,
}

#[derive(Debug, PartialEq)]
struct Update {
    agent: String,
    id: String,
    name: Option<String>,
    patch: Option<serde_json::Value>,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static CONTROLS: Cell<Option<Controls>> = const { Cell::new(None) };
    static EXISTING: RefCell<Option<Integration>> = const { RefCell::new(None) };
    static CREATES: RefCell<Vec<Create>> = const { RefCell::new(Vec::new()) };
    static UPDATES: RefCell<Vec<Update>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn capture(controls: Controls) {
    CONTROLS.with(|slot| slot.set(Some(controls)));
}

pub(super) mod request_api {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    pub async fn create_http_integration(
        agent: &str,
        name: &str,
        url: &str,
        method: &str,
        headers: &HashMap<String, String>,
        body_schema: &serde_json::Value,
        auth: HttpAuthKind,
        credential: Option<&str>,
        tool_name: &str,
        description: &str,
    ) -> Result<Integration, String> {
        if !ACTIVE.with(Cell::get) {
            return crate::net::api::create_http_integration(
                agent,
                name,
                url,
                method,
                headers,
                body_schema,
                auth,
                credential,
                tool_name,
                description,
            )
            .await;
        }
        CREATES.with(|calls| {
            calls.borrow_mut().push(Create {
                agent: agent.into(),
                name: name.into(),
                url: url.into(),
                method: method.into(),
                headers: headers.clone(),
                body_schema: body_schema.clone(),
                auth,
                credential: credential.map(str::to_string),
                tool_name: tool_name.into(),
                description: description.into(),
            });
        });
        Err("response withheld".into())
    }

    pub async fn update_integration(
        agent: &str,
        id: &str,
        name: Option<&str>,
        patch: Option<&serde_json::Value>,
    ) -> Result<Integration, String> {
        if !ACTIVE.with(Cell::get) {
            return crate::net::api::update_integration(agent, id, name, patch).await;
        }
        UPDATES.with(|calls| {
            calls.borrow_mut().push(Update {
                agent: agent.into(),
                id: id.into(),
                name: name.map(str::to_string),
                patch: patch.cloned(),
            });
        });
        Err("response withheld".into())
    }
}

#[component]
pub(super) fn NativeBackdrop(
    on_close: EventHandler<()>,
    children: Element,
    backdrop_class: Option<String>,
) -> Element {
    if ACTIVE.with(Cell::get) {
        children
    } else {
        rsx! {
            crate::components::shell::ModalBackdrop { on_close, children, backdrop_class }
        }
    }
}

fn form() -> Element {
    ACTIVE.with(|active| active.set(true));
    use_drop(|| ACTIVE.with(|active| active.set(false)));
    use_context_provider(|| Signal::new(IntegrationsState::default()));
    use_context_provider(|| Signal::new(ToastState::default()));
    let existing = EXISTING.with(|existing| existing.borrow().clone());
    rsx! { HttpFormModal { agent_id: "agent", existing, on_close: move |_| {} } }
}

fn start(existing: Option<Integration>) -> VirtualDom {
    EXISTING.with(|slot| *slot.borrow_mut() = existing);
    CREATES.with(|calls| calls.borrow_mut().clear());
    UPDATES.with(|calls| calls.borrow_mut().clear());
    let mut dom = VirtualDom::new(form);
    dom.rebuild_in_place();
    dom
}

fn controls() -> Controls {
    CONTROLS.with(Cell::get).unwrap()
}

fn save(dom: &mut VirtualDom) {
    dom.in_runtime(|| controls().save.call(()));
    dom.render_immediate(&mut NoOpMutations);
}

fn existing(auth: HttpAuthKind) -> Integration {
    serde_json::from_value(serde_json::json!({
        "id": "integration", "agent_id": "agent", "kind": "http",
        "name": "Display name", "scope": "self_only", "created_at": 0,
        "config": {
            "kind": "http", "url": "https://example.com/old", "method": "POST",
            "headers": {"X-Keep": "unchanged"}, "body_schema": {},
            "auth_kind": auth, "credential_status": "set",
            "tool_name": "independent_tool", "tool_description": "Original description"
        }
    }))
    .unwrap()
}

#[test]
fn actual_edit_submission_matches_http_whitelist_without_renaming_tool_or_auth() {
    for auth in [
        HttpAuthKind::Bearer,
        HttpAuthKind::Bot,
        HttpAuthKind::UrlInline,
    ] {
        let mut dom = start(Some(existing(auth)));
        dom.in_runtime(|| {
            let mut controls = controls();
            controls.name.set("  New display name  ".into());
            controls.url.set(" https://example.com/new ".into());
            controls.method.set("PATCH".into());
            controls.headers.set(vec![
                (" X-Custom ".into(), "value".into()),
                ("  ".into(), "ignored".into()),
            ]);
            controls.body.set(r#"{"type":"object"}"#.into());
            controls.description.set("Updated description".into());
        });
        save(&mut dom);
        UPDATES.with(|calls| {
            assert_eq!(
                *calls.borrow(),
                [Update {
                    agent: "agent".into(),
                    id: "integration".into(),
                    name: Some("New display name".into()),
                    patch: Some(serde_json::json!({
                        "kind": "http", "url": "https://example.com/new", "method": "PATCH",
                        "headers": {"X-Custom": "value"}, "body_schema": {"type": "object"},
                        "tool_description": "Updated description"
                    })),
                }]
            );
        });
        CREATES.with(|calls| assert!(calls.borrow().is_empty()));
        assert_eq!(*controls().auth.read(), auth);
    }
}

#[test]
fn actual_create_submission_remains_tokenless_for_supported_auth_choices() {
    for auth in [
        HttpAuthKind::None,
        HttpAuthKind::Bearer,
        HttpAuthKind::ApiKey,
        HttpAuthKind::Basic,
    ] {
        let mut dom = start(None);
        dom.in_runtime(|| {
            let mut controls = controls();
            controls.name.set(" post_thing ".into());
            controls.url.set(" https://example.com/api ".into());
            controls.auth.set(auth);
        });
        save(&mut dom);
        CREATES.with(|calls| {
            assert_eq!(
                *calls.borrow(),
                [Create {
                    agent: "agent".into(),
                    name: "post_thing".into(),
                    url: "https://example.com/api".into(),
                    method: "POST".into(),
                    headers: HashMap::new(),
                    body_schema: serde_json::json!({}),
                    auth,
                    credential: None,
                    tool_name: "post_thing".into(),
                    description: String::new(),
                }]
            );
        });
        UPDATES.with(|calls| assert!(calls.borrow().is_empty()));
    }
}

#[test]
fn invalid_form_input_never_reaches_http_dispatch() {
    let mut dom = start(None);
    save(&mut dom);
    dom.in_runtime(|| controls().name.set("valid_name".into()));
    save(&mut dom);
    dom.in_runtime(|| {
        let mut controls = controls();
        controls.url.set("https://example.com".into());
        controls.body.set("invalid JSON".into());
    });
    save(&mut dom);
    CREATES.with(|calls| assert!(calls.borrow().is_empty()));
    UPDATES.with(|calls| assert!(calls.borrow().is_empty()));
}

#[test]
fn edit_renders_fixed_auth_and_independent_tool_identity_without_credential_entry() {
    EXISTING.with(|slot| *slot.borrow_mut() = Some(existing(HttpAuthKind::Bot)));
    let mut dom = VirtualDom::new(form);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("bot (fixed)"));
    assert!(html.contains("independent_tool"));
    assert!(html.contains("This form cannot store credentials."));
    assert!(!html.contains("type=\"password\""));
    assert!(!html.contains("value=\"bearer\""));
}

#[test]
fn create_explains_agent_credential_setup_without_password_entry() {
    EXISTING.with(|slot| *slot.borrow_mut() = None);
    let mut dom = VirtualDom::new(form);
    dom.rebuild_in_place();
    let mut controls = controls();
    dom.in_runtime(|| controls.auth.set(HttpAuthKind::Bearer));
    dom.render_immediate(&mut NoOpMutations);
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("This form cannot store credentials."));
    assert!(!html.contains("type=\"password\""));
}
