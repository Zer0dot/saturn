//! `?config=connections` opens Configuration → Connections with GitHub
//! selected, once per page load; the parameter is then removed from the URL
//! so a reload or back does not reopen it.

const PARAM: &str = "config=connections";

thread_local! {
    static REQUESTED: bool = take();
}

/// Whether this page was opened on Connections' GitHub row.
pub fn requested() -> bool {
    REQUESTED.with(|requested| *requested)
}

#[cfg(target_arch = "wasm32")]
fn take() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let location = window.location();
    let search = location.search().unwrap_or_default();
    if !asks(&search) {
        return false;
    }
    if let Ok(history) = window.history() {
        let url = format!(
            "{}{}{}",
            location.pathname().unwrap_or_default(),
            without(&search),
            location.hash().unwrap_or_default()
        );
        let state = history.state().unwrap_or(wasm_bindgen::JsValue::NULL);
        let _ = history.replace_state_with_url(&state, "", Some(&url));
    }
    true
}

#[cfg(not(target_arch = "wasm32"))]
fn take() -> bool {
    false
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
pub fn initial_row(requested: bool) -> Option<String> {
    requested.then(|| "github".to_string())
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
        assert_eq!(initial_row(true).as_deref(), Some("github"));
        assert_eq!(initial_row(false), None);
        assert!(!requested(), "native loads never ask");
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
