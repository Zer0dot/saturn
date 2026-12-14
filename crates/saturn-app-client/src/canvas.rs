//! Canvas path prefix. A non-default canvas is served under `/c/{id}/`;
//! the default canvas lives at the root and has an empty prefix.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;

const API_PATH: &str = "/api/v1";

/// `/c/{id}` when `pathname` is inside a canvas, else `""`.
pub fn prefix_of(pathname: &str) -> &str {
    let Some(rest) = pathname.strip_prefix("/c/") else {
        return "";
    };
    let id = rest.split('/').next().unwrap_or_default();
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if valid {
        &pathname[..3 + id.len()]
    } else {
        ""
    }
}

thread_local! {
    static PREFIX: Cell<&'static str> = Cell::new(detect());
}

#[cfg(target_arch = "wasm32")]
fn detect() -> &'static str {
    let pathname = web_sys::window()
        .and_then(|window| window.location().pathname().ok())
        .unwrap_or_default();
    match prefix_of(&pathname) {
        "" => "",
        prefix => Box::leak(prefix.to_owned().into_boxed_str()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn detect() -> &'static str {
    ""
}

/// This page's canvas prefix, read once from `location.pathname`.
pub fn prefix() -> &'static str {
    PREFIX.with(Cell::get)
}

/// Whether this page is the default canvas at the root.
pub fn is_default() -> bool {
    prefix().is_empty()
}

/// Runs `f` as if the page were served under `prefix` (native tests only).
#[cfg(not(target_arch = "wasm32"))]
pub fn with_prefix<T>(prefix: &'static str, f: impl FnOnce() -> T) -> T {
    let previous = PREFIX.with(|cell| cell.replace(prefix));
    let out = f();
    PREFIX.with(|cell| cell.set(previous));
    out
}

/// Storage key for state that names canvas-local entities (agent ids,
/// routes, selections): `base` on the default canvas, `{base}@{id}` under
/// `/c/{id}`. User-wide preferences keep their bare key.
pub fn scoped_key(base: &str) -> Cow<'_, str> {
    match prefix().strip_prefix("/c/") {
        Some(id) => Cow::Owned(format!("{base}@{id}")),
        None => Cow::Borrowed(base),
    }
}

/// The default canvas, opened on Connections' GitHub row (the production UI
/// honours `config=connections`), keeping this page's query.
pub fn default_canvas_url() -> String {
    #[cfg(target_arch = "wasm32")]
    let search = web_sys::window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    let search = String::new();
    let search = search.trim_start_matches('?');
    if search.is_empty() {
        "/?config=connections".to_string()
    } else {
        format!("/?{search}&config=connections")
    }
}
/// Invite link into this page's canvas: `{origin}{prefix}/#/invite/{token}`.
pub fn invite_url(origin: &str, token: &str) -> String {
    format!("{origin}{}/#/invite/{token}", prefix())
}

/// Displays as `{prefix}/api/v1`.
#[derive(Clone, Copy, Debug)]
pub struct ApiBase;

impl fmt::Display for ApiBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{API_PATH}", prefix())
    }
}

/// Percent-encode a single URL path segment.
pub fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `{scheme}//{host}{prefix}/ws`.
pub fn ws_url(ws_scheme: &str, host: &str) -> String {
    format!("{ws_scheme}//{host}{}/ws", prefix())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_is_parsed_only_from_a_canvas_path() {
        for (pathname, expected) in [
            ("/", ""),
            ("", ""),
            ("/c/abc/", "/c/abc"),
            ("/c/abc", "/c/abc"),
            ("/c/a_b-9/x/y", "/c/a_b-9"),
            ("/c/", ""),
            ("/c", ""),
            ("/cx/abc", ""),
            ("/c/a.b/", ""),
            ("/c/é/", ""),
            ("/x/c/abc/", ""),
        ] {
            assert_eq!(prefix_of(pathname), expected, "{pathname}");
        }
        assert_eq!(prefix_of(&format!("/c/{}/", "a".repeat(64))).len(), 67);
        assert_eq!(prefix_of(&format!("/c/{}/", "a".repeat(65))), "");
    }

    #[test]
    fn api_base_and_ws_follow_the_prefix() {
        assert_eq!(ApiBase.to_string(), "/api/v1");
        assert_eq!(ws_url("wss:", "saturn.test"), "wss://saturn.test/ws");
        with_prefix("/c/abc", || {
            assert_eq!(ApiBase.to_string(), "/c/abc/api/v1");
            assert_eq!(
                ws_url("ws:", "localhost:3100"),
                "ws://localhost:3100/c/abc/ws"
            );
        });
        assert!(is_default());
    }

    #[test]
    fn scoped_keys_and_invite_links_follow_the_prefix() {
        assert!(matches!(
            scoped_key("saturn_drafts_v1"),
            Cow::Borrowed("saturn_drafts_v1")
        ));
        assert_eq!(
            invite_url("https://saturn.test", "tok_1"),
            "https://saturn.test/#/invite/tok_1"
        );
        with_prefix("/c/x", || {
            assert_eq!(scoped_key("saturn_drafts_v1"), "saturn_drafts_v1@x");
            assert_eq!(
                invite_url("https://saturn.test", "tok_1"),
                "https://saturn.test/c/x/#/invite/tok_1"
            );
        });
    }
}
