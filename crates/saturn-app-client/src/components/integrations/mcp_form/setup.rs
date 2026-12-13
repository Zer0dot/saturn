use super::McpSetup;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn submission(setup: &McpSetup, replace: bool, values: Vec<(String, FormValue)>) -> Option<Value> {
    let mut body = json!({
        "server": setup.server,
        "issuer": setup.issuer,
        "authorization_endpoint": setup.authorization_endpoint,
        "token_endpoint": setup.token_endpoint,
        "redirect_uri": setup.redirect_uri,
    });
    let mut scopes = Vec::new();
    for (key, value) in values {
        let FormValue::Text(text) = value else {
            continue;
        };
        match key.as_str() {
            "accept_default_scopes" if setup.scopes.is_empty() && text == "yes" => {
                body["accept_default_scopes"] = true.into();
            }
            "scope" if setup.scopes.contains(&text) => scopes.push(text),
            "client_id" if replace => body["client_id"] = text.into(),
            "client_secret" if replace && setup.secret_supported && !text.is_empty() => {
                body["client_secret"] = text.into();
            }
            _ => {}
        }
    }
    if scopes.is_empty() && body["accept_default_scopes"] != true {
        return None;
    }
    body["scopes"] = scopes.into();
    Some(body)
}

fn client_link(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        !host.is_empty()
            && !host.contains('@')
            && !url.contains('\\')
            && url.bytes().all(|b| b.is_ascii_graphic())
    })
}

#[component]
pub(super) fn SetupForm(setup: Box<McpSetup>, on_prepare: EventHandler<Option<Value>>) -> Element {
    let mut replace = use_signal(|| !setup.client_saved);
    let mut missing_scope = use_signal(|| false);
    let mut feedback = use_signal(|| "Copy redirect URI");
    let redirect = setup.redirect_uri.clone();
    let confirmed = setup.clone();
    let destinations = [
        ("MCP server", &setup.server),
        ("Issuer", &setup.issuer),
        ("Authorization endpoint", &setup.authorization_endpoint),
        ("Token endpoint", &setup.token_endpoint),
        ("Redirect URI", &setup.redirect_uri),
    ];
    rsx! {
        form {
            class: "flex flex-col gap-2 text-xs text-gray-200 min-w-0 break-all",
            method: "post", autocomplete: "off",
            onsubmit: move |event| {
                event.prevent_default();
                event.stop_propagation();
                if let Some(body) = submission(&confirmed, replace(), event.values()) {
                    on_prepare.call(Some(body));
                } else {
                    missing_scope.set(true);
                }
            },
            strong { "Check the OAuth destinations" }
            dl {
                for (label, value) in destinations {
                    dt { class: "text-gray-400", "{label}" }
                    dd { class: "select-text font-mono", "{value}" }
                }
            }
            button { r#type: "button", class: "self-start text-blue-300 underline",
                onclick: move |_| {
                    let redirect = redirect.clone();
                    async move {
                        let copied = copy(&redirect).await;
                        feedback.set(if copied { "Copied" } else { "Copy failed — select URI above" });
                    }
                }, "{feedback}"
            }
            if let Some(guide) = &setup.guide {
                aside { class: "border border-gray-700 rounded p-2 bg-gray-950 space-y-1",
                    strong { class: "text-amber-300", "Agent suggestions — verify independently" }
                    ol { class: "list-decimal pl-4 break-words",
                        for step in &guide.steps { li { "{step}" } }
                    }
                    if let Some(url) = guide.client_url.as_deref().filter(|u| client_link(u)) {
                        a { href: "{url}", target: "_blank", rel: "noopener noreferrer", class: "text-blue-300 underline", "{url}" }
                    }
                }
            }
            if setup.client_saved {
                label { input { r#type: "checkbox", checked: replace(), onchange: move |e| replace.set(e.checked()) } " Replace saved client" }
            }
            if replace() {
                p { "Register an OAuth client with the provider using the exact redirect URI above. Enter credentials here, never in chat." }
                label { "Client ID"
                    input { class: "block w-full rounded bg-gray-950 p-2", name: "client_id", r#type: "password", autocomplete: "new-password", required: true }
                }
                if setup.secret_supported {
                    label {
                        if setup.secret_required { "Client secret" } else { "Client secret (optional)" }
                        input { class: "block w-full rounded bg-gray-950 p-2", name: "client_secret", r#type: "password", autocomplete: "new-password", required: setup.secret_required }
                    }
                }
            }
            if setup.scopes.is_empty() {
                label {
                    input { r#type: "checkbox", name: "accept_default_scopes", value: "yes", required: true }
                    " Use provider-default permissions. Their scope is unknown until sign-in."
                }
            } else {
                fieldset { class: "min-w-0",
                    legend { "Select one or more scopes" }
                    if missing_scope() { span { class: "text-red-300", role: "alert", "Choose at least one scope." } }
                    for scope in &setup.scopes {
                        label { class: "block",
                            input { r#type: "checkbox", name: "scope", value: "{scope}", onchange: move |_| missing_scope.set(false) }
                            " {scope}"
                            if setup.guide.as_ref().is_some_and(|g| g.recommended_scopes.contains(scope)) {
                                span { class: "text-amber-300", " (agent suggestion)" }
                            }
                        }
                    }
                }
            }
            button { class: "self-start bg-amber-500 text-gray-950 rounded px-2 py-1", r#type: "submit",
                if replace() { "Save client and prepare sign-in" } else { "Use saved client" }
            }
        }
    }
}

async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let navigator = window.navigator();
    if !js_sys::Reflect::has(navigator.as_ref(), &"clipboard".into()).unwrap_or(false) {
        return false;
    }
    wasm_bindgen_futures::JsFuture::from(navigator.clipboard().write_text(text))
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_details_are_bound_to_explicit_scopes_and_client_choice() {
        let destinations = json!({
            "server":"mcp.example", "issuer":"https://issuer.example/",
            "authorization_endpoint":"https://auth.example/", "token_endpoint":"https://token.example/",
            "redirect_uri":"https://saturn.example/callback", "scopes":["read"]
        });
        let mut setup = McpSetup {
            server: "mcp.example".into(),
            issuer: "https://issuer.example/".into(),
            authorization_endpoint: "https://auth.example/".into(),
            token_endpoint: "https://token.example/".into(),
            redirect_uri: "https://saturn.example/callback".into(),
            scopes: vec!["read".into(), "write".into()],
            client_saved: true,
            secret_required: false,
            secret_supported: true,
            guide: None,
        };
        let input = |name: &str, value: &str| (name.to_owned(), FormValue::Text(value.into()));
        let values = vec![
            input("client_id", "demo"),
            input("client_secret", "fixture"),
            input("scope", "read"),
            input("scope", "unknown"),
        ];
        assert_eq!(submission(&setup, false, vec![]), None);
        assert_eq!(
            submission(&setup, false, values.clone()).unwrap(),
            destinations
        );
        let mut fresh = destinations;
        fresh["client_id"] = "demo".into();
        fresh["client_secret"] = "fixture".into();
        assert_eq!(submission(&setup, true, values.clone()).unwrap(), fresh);
        setup.scopes.clear();
        setup.secret_supported = false;
        fresh["scopes"] = json!([]);
        fresh.as_object_mut().unwrap().remove("client_secret");
        assert_eq!(submission(&setup, false, vec![]), None);
        assert_eq!(submission(&setup, true, values.clone()), None);
        let mut values = values;
        values.push(input("accept_default_scopes", "yes"));
        fresh["accept_default_scopes"] = json!(true);
        assert_eq!(submission(&setup, true, values).unwrap(), fresh);
    }
}
