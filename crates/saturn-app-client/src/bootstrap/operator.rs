use wasm_bindgen::JsValue;

const BOOTSTRAP_ERROR: &str =
    "Browser authorization failed; reopen Saturn from the trusted launcher";

fn fragment_token(fragment: &str) -> Result<Option<String>, &'static str> {
    let mut tokens = fragment
        .trim_start_matches('#')
        .split('&')
        .filter_map(|part| part.strip_prefix("operator="));
    let Some(token) = tokens.next() else {
        return Ok(None);
    };
    if tokens.next().is_some()
        || !(32..=1024).contains(&token.len())
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(BOOTSTRAP_ERROR);
    }
    Ok(Some(token.to_string()))
}

pub fn consume_fragment() -> Result<Option<String>, &'static str> {
    let Some(window) = web_sys::window() else {
        return Ok(None);
    };
    let location = window.location();
    let fragment = location.hash().map_err(|_| BOOTSTRAP_ERROR)?;
    let token = fragment_token(&fragment);
    if matches!(token, Ok(None)) {
        return token;
    }
    let path = location.pathname().map_err(|_| BOOTSTRAP_ERROR)?;
    let search = location.search().map_err(|_| BOOTSTRAP_ERROR)?;
    // Clear even malformed carriers before any API request or error reporting.
    window
        .history()
        .and_then(|history| {
            history.replace_state_with_url(&JsValue::NULL, "", Some(&format!("{path}{search}")))
        })
        .map_err(|_| BOOTSTRAP_ERROR)?;
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_fragment_accepts_launcher_token_without_exposing_it_in_errors() {
        let secret = "a".repeat(64);
        assert_eq!(
            fragment_token(&format!("#operator={secret}")),
            Ok(Some(secret))
        );
        assert_eq!(fragment_token("#canvas"), Ok(None));
        for fragment in [
            "#operator=short",
            "#operator=first&operator=second",
            "#operator=%61",
        ] {
            let err = fragment_token(fragment).unwrap_err();
            assert_eq!(err, BOOTSTRAP_ERROR);
            assert!(!err.contains(fragment));
        }
    }
}
