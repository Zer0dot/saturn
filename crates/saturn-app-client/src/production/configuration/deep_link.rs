//! Consume a Settings destination once, without authorizing anything.

use super::Category;

const PARAM: &str = "config=connections";

thread_local! {
    static REQUESTED: Option<Category> = take();
}

pub fn requested() -> Option<Category> {
    REQUESTED.with(|requested| *requested)
}

#[cfg(target_arch = "wasm32")]
fn take() -> Option<Category> {
    let window = web_sys::window()?;
    let location = window.location();
    let search = location.search().unwrap_or_default();
    let hash = location.hash().unwrap_or_default();
    let category = destination(&search, &hash)?;
    if let Ok(history) = window.history() {
        let url = format!(
            "{}{}{}",
            location.pathname().unwrap_or_default(),
            without(&search),
            if category == Category::Integrations {
                ""
            } else {
                &hash
            }
        );
        let state = history.state().unwrap_or(wasm_bindgen::JsValue::NULL);
        let _ = history.replace_state_with_url(&state, "", Some(&url));
    }
    Some(category)
}

#[cfg(not(target_arch = "wasm32"))]
fn take() -> Option<Category> {
    None
}

#[cfg(any(target_arch = "wasm32", test))]
fn destination(search: &str, hash: &str) -> Option<Category> {
    if hash == "#mcp-setup" {
        Some(Category::Integrations)
    } else {
        asks(search).then_some(Category::Connections)
    }
}

/// The query string asks for Connections.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn asks(search: &str) -> bool {
    search
        .trim_start_matches('?')
        .split('&')
        .any(|p| p == PARAM)
}

/// `search` without the parameter: `""` or `?rest`.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn without(search: &str) -> String {
    let rest: Vec<_> = search
        .trim_start_matches('?')
        .split('&')
        .filter(|p| !p.is_empty() && *p != PARAM)
        .collect();
    if rest.is_empty() {
        String::new()
    } else {
        format!("?{}", rest.join("&"))
    }
}

/// The Connections row to select first.
pub fn initial_row(requested: Option<Category>) -> Option<String> {
    (requested == Some(Category::Connections)).then(|| "github".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parameter_opens_github_and_a_plain_load_does_not() {
        assert!(asks("?ui-production=1&config=connections"));
        assert!(asks("?config=connections"));
        for plain in [
            "",
            "?",
            "?ui-production=1",
            "?config=connectionsx",
            "?xconfig=connections",
        ] {
            assert!(!asks(plain), "{plain}");
        }
        assert_eq!(
            initial_row(Some(Category::Connections)).as_deref(),
            Some("github")
        );
        assert_eq!(initial_row(None), None);
        assert!(requested().is_none(), "native loads never ask");
    }

    #[test]
    fn desktop_handoff_opens_integrations_without_selecting_a_connection() {
        let setup = destination("", "#mcp-setup");
        assert_eq!(setup, Some(Category::Integrations));
        assert_eq!(initial_row(setup), None);
        assert_eq!(destination("", "#mcp-setup/other"), None);
        assert_eq!(
            destination("?config=connections", ""),
            Some(Category::Connections)
        );
    }

    #[test]
    fn removing_the_parameter_keeps_the_rest_of_the_query() {
        assert_eq!(
            without("?ui-production=1&config=connections"),
            "?ui-production=1"
        );
        assert_eq!(without("?config=connections&a=b"), "?a=b");
        assert_eq!(without("?config=connections"), "");
        assert_eq!(without(""), "");
    }
}
