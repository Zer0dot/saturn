//! Canvas invite links: `{prefix}/#/invite/{token}`.

use wasm_bindgen::JsValue;

use super::{post, BASE_URL};

const INVALID_INVITE: &str = "This invite link is invalid or has expired";

fn fragment_token(fragment: &str) -> Option<&str> {
    let token = fragment.strip_prefix("#/invite/")?;
    ((1..=1024).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then_some(token)
}

fn pending_token() -> Option<String> {
    let fragment = web_sys::window()?.location().hash().ok()?;
    fragment_token(&fragment).map(str::to_owned)
}

fn clear_fragment() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let location = window.location();
    let path = location.pathname().unwrap_or_else(|_| "/".into());
    let search = location.search().unwrap_or_default();
    if let Ok(history) = window.history() {
        let _ =
            history.replace_state_with_url(&JsValue::NULL, "", Some(&format!("{path}{search}")));
    }
}

/// What an accept response means for the link still in the address bar.
#[derive(Debug, PartialEq)]
enum Outcome {
    Joined,
    /// Not signed in yet: keep the link and retry after login.
    SignInFirst,
    Rejected(&'static str),
}

fn classify(status: u16) -> Outcome {
    match status {
        200 | 204 => Outcome::Joined,
        401 => Outcome::SignInFirst,
        404 => Outcome::Rejected(INVALID_INVITE),
        _ => Outcome::Rejected("The invite could not be accepted; open the link again to retry"),
    }
}

/// Accepts the invite link this page was opened with, if any. Must run before
/// the first member-gated request. `None`: no link, or it waits for sign-in.
pub async fn accept_pending_invite() -> Option<Result<(), &'static str>> {
    let token = pending_token()?;
    let status = match post(&format!("{BASE_URL}/canvas/invites/accept"))
        .json(&serde_json::json!({ "token": token }))
    {
        Ok(request) => match request.send().await {
            Ok(response) if super::auth::missing_operator_authority(&response).await => {
                super::auth::local_canvas_session(Some(&token))
                    .await
                    .unwrap_or(403)
            }
            Ok(response) => response.status(),
            Err(_) => 0,
        },
        Err(_) => 0,
    };
    match classify(status) {
        Outcome::SignInFirst => None,
        Outcome::Joined => {
            clear_fragment();
            Some(Ok(()))
        }
        Outcome::Rejected(message) => {
            clear_fragment();
            Some(Err(message))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_fragment_yields_only_a_well_formed_token() {
        assert_eq!(fragment_token("#/invite/Ab3_-x"), Some("Ab3_-x"));
        for fragment in [
            "",
            "#",
            "#/invite/",
            "#/invite/a/b",
            "#/invite/a%20b",
            "#invite/abc",
            "#saturn/chat/abc",
            "#operator=abc",
        ] {
            assert_eq!(fragment_token(fragment), None, "{fragment}");
        }
        assert_eq!(
            fragment_token(&format!("#/invite/{}", "a".repeat(1025))),
            None
        );
    }

    #[test]
    fn built_invite_links_parse_back_on_any_canvas() {
        use saturn_app_client::canvas::{invite_url, prefix_of, with_prefix};
        for prefix in ["", "/c/x"] {
            let url = with_prefix(prefix, || invite_url("https://saturn.test", "Ab3_-x"));
            let rest = url.strip_prefix("https://saturn.test").unwrap();
            let (path, fragment) = rest.split_at(rest.find('#').unwrap());
            assert_eq!(prefix_of(path), prefix, "{url}");
            assert_eq!(fragment_token(fragment), Some("Ab3_-x"), "{url}");
        }
    }

    #[test]
    fn only_sign_in_keeps_the_invite_link_for_a_retry() {
        assert_eq!(classify(200), Outcome::Joined);
        assert_eq!(classify(204), Outcome::Joined);
        assert_eq!(classify(401), Outcome::SignInFirst);
        assert_eq!(classify(404), Outcome::Rejected(INVALID_INVITE));
        assert!(matches!(classify(500), Outcome::Rejected(_)));
        assert!(matches!(classify(0), Outcome::Rejected(_)));
    }
}
