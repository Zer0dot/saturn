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

/// One request the form sent: the edited row (`None` = create) and its fields.
#[derive(Debug, PartialEq)]
struct Submission {
    agent: String,
    id: Option<String>,
    name: Option<String>,
    config: serde_json::Value,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static CONTROLS: Cell<Option<Controls>> = const { Cell::new(None) };
    static EXISTING: RefCell<Option<Integration>> = const { RefCell::new(None) };
    static SUBMITTED: RefCell<Vec<Submission>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn capture(controls: Controls) {
    CONTROLS.with(|slot| slot.set(Some(controls)));
}

pub(super) mod request_api {
    use super::*;

    fn submit(
        agent: &str,
        id: Option<&str>,
        name: Option<&str>,
        config: serde_json::Value,
    ) -> Result<Integration, String> {
        SUBMITTED.with(|calls| {
            calls.borrow_mut().push(Submission {
                agent: agent.into(),
                id: id.map(Into::into),
                name: name.map(Into::into),
                config,
            });
        });
        Err("response withheld".into())
    }

    pub async fn create_http_integration(
        agent: &str,
        body: serde_json::Value,
    ) -> Result<Integration, String> {
        if ACTIVE.with(Cell::get) {
            return submit(agent, None, None, body);
        }
        crate::net::api::create_http_integration(agent, body).await
    }

    pub async fn update_integration(
        agent: &str,
        id: &str,
        name: &str,
        patch: serde_json::Value,
    ) -> Result<Integration, String> {
        if ACTIVE.with(Cell::get) {
            return submit(agent, Some(id), Some(name), patch);
        }
        crate::net::api::update_integration(agent, id, name, patch).await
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
    SUBMITTED.with(|calls| calls.borrow_mut().clear());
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

fn submitted() -> Vec<Submission> {
    SUBMITTED.with(RefCell::take)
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
        assert_eq!(
            submitted(),
            [Submission {
                agent: "agent".into(),
                id: Some("integration".into()),
                name: Some("New display name".into()),
                config: serde_json::json!({
                    "kind": "http", "url": "https://example.com/new", "method": "PATCH",
                    "headers": {"X-Custom": "value"}, "body_schema": {"type": "object"},
                    "tool_description": "Updated description"
                }),
            }]
        );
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
        assert_eq!(
            submitted(),
            [Submission {
                agent: "agent".into(),
                id: None,
                name: None,
                config: serde_json::json!({
                    "kind": "http", "name": "post_thing", "url": "https://example.com/api",
                    "method": "POST", "headers": {}, "body_schema": {}, "auth_kind": auth,
                    "tool_name": "post_thing", "tool_description": ""
                }),
            }]
        );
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
    assert!(submitted().is_empty());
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
