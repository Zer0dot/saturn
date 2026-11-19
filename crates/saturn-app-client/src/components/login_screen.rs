use dioxus::prelude::*;

use crate::models::CurrentUserState;
use crate::net::api::{self, AuthError};

/// Which door the screen offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoginMode {
    /// Display-name form: every open build; hosted builds on loopback.
    NameForm,
    /// Edge-terminated Google OIDC: hosted builds on a non-loopback host.
    #[cfg(feature = "hosted")]
    Google,
}

/// Loopback = dev/selfhost: no edge runs there to answer `/auth/google/start`.
#[cfg(feature = "hosted")]
fn login_mode() -> LoginMode {
    if is_loopback_host() {
        LoginMode::NameForm
    } else {
        LoginMode::Google
    }
}

/// Open builds ship no edge: the name form is the only door, on any host.
#[cfg(not(feature = "hosted"))]
fn login_mode() -> LoginMode {
    LoginMode::NameForm
}

/// Full-screen login overlay; always rendered, hidden via `visible`
/// (toggling display avoids Dioxus 0.7 VDOM crashes on unmount).
#[component]
pub fn LoginScreen(visible: bool) -> Element {
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut display_name = use_signal(String::new);
    let mut submitting = use_signal(|| false);
    // Name the server reported as taken; `Some` shows the "log in as X?" step.
    let mut pending_existing = use_signal(|| None::<String>);

    let error = current_user.read().error.clone();
    let mode = login_mode();

    let mut submit = move |existing: bool| {
        let name = if existing {
            pending_existing.read().clone().unwrap_or_default()
        } else {
            display_name.read().trim().to_string()
        };
        if name.is_empty() || submitting() {
            return;
        }
        submitting.set(true);
        pending_existing.set(None);
        current_user.write().error = None;
        let tz = crate::helpers::timezone::browser_timezone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::login(&name, tz.as_deref(), existing).await {
                Ok(user) => {
                    let mut cu = current_user.write();
                    cu.user = Some(user);
                    cu.error = None;
                    cu.loading = false;
                }
                Err(AuthError::NameExists(taken)) => pending_existing.set(Some(taken)),
                Err(AuthError::InvalidDisplayName(msg)) => {
                    current_user.write().error = Some(msg);
                }
                Err(AuthError::Unauthorized) => {
                    current_user.write().error = Some("login rejected by server".to_string());
                }
                Err(AuthError::Network(msg)) => {
                    current_user.write().error = Some(msg);
                }
            }
            submitting.set(false);
        });
    };

    let button_label = if submitting() {
        "Signing in..."
    } else {
        "Continue"
    };
    let button_disabled = submitting() || display_name.read().trim().is_empty();

    let subtitle = match mode {
        LoginMode::NameForm => "Pick a name to enter the canvas.",
        #[cfg(feature = "hosted")]
        LoginMode::Google => "Sign in to enter the canvas.",
    };
    let door = match mode {
        LoginMode::NameForm => rsx! {
            form {
                class: "flex flex-col gap-3",
                onsubmit: move |evt| {
                    evt.prevent_default();
                    submit(false);
                },
                input {
                    class: "w-full bg-gray-800 border border-gray-600 rounded px-3 py-2 text-sm text-white focus:outline-none focus:border-blue-500",
                    r#type: "text",
                    placeholder: "Display name",
                    maxlength: "64",
                    value: "{display_name}",
                    oninput: move |evt| display_name.set(evt.value()),
                }
                button {
                    class: "w-full text-sm font-medium rounded px-4 py-2 transition-colors",
                    class: if button_disabled {
                        "bg-gray-700 text-gray-400 cursor-not-allowed"
                    } else {
                        "bg-gold hover:bg-amber text-bg"
                    },
                    r#type: "submit",
                    disabled: button_disabled,
                    "{button_label}"
                }
            }
        },
        #[cfg(feature = "hosted")]
        LoginMode::Google => google_sign_in(),
    };

    rsx! {
        div {
            class: if visible { "fixed inset-0 z-50 bg-gray-950 flex items-center justify-center" } else { "hidden" },
            div {
                class: "bg-gray-900 border border-gray-700 rounded-lg shadow-2xl w-96 p-6 flex flex-col gap-4",
                div {
                    class: "flex flex-col gap-1",
                    h1 {
                        class: "text-lg font-semibold text-white",
                        "Saturn"
                    }
                    p {
                        class: "text-xs text-gray-400",
                        "{subtitle}"
                    }
                }
                {door}
                if let Some(taken) = pending_existing() {
                    div {
                        class: "flex flex-col gap-2 text-sm text-gray-300",
                        p {
                            "A user named "
                            span { class: "font-semibold text-white", "{taken}" }
                            " already exists. Log in as {taken}?"
                        }
                        div {
                            class: "flex gap-2",
                            button {
                                class: "flex-1 bg-gold hover:bg-amber text-bg text-sm font-medium rounded px-3 py-2 transition-colors",
                                r#type: "button",
                                disabled: submitting(),
                                onclick: move |_| submit(true),
                                "Log in as {taken}"
                            }
                            button {
                                class: "flex-1 border border-gray-600 text-gray-300 hover:text-white text-sm rounded px-3 py-2 transition-colors",
                                r#type: "button",
                                onclick: move |_| pending_existing.set(None),
                                "Use another name"
                            }
                        }
                    }
                }
                if let Some(err) = error {
                    div {
                        class: "text-xs text-red-400",
                        "{err}"
                    }
                }
            }
        }
    }
}

/// Hands the browser to the edge's OIDC start; a full navigation, not a fetch.
#[cfg(feature = "hosted")]
fn google_sign_in() -> Element {
    let go = move |_evt: Event<MouseData>| {
        if let Some(window) = web_sys::window() {
            let location = window.location();
            let path = location.pathname().unwrap_or_default();
            let search = location.search().unwrap_or_default();
            let _ = location.set_href(&hosted_login_url(&path, &search));
        }
    };
    rsx! {
        button {
            class: "w-full flex items-center justify-center gap-2 bg-white hover:bg-gray-100 text-bg text-sm font-medium rounded px-4 py-2 transition-colors",
            onclick: go,
            // Inline Google "G" mark — avoids a network fetch on login.
            svg {
                width: "18",
                height: "18",
                view_box: "0 0 18 18",
                path {
                    d: "M17.64 9.205c0-.639-.057-1.252-.164-1.841H9v3.481h4.844a4.14 4.14 0 0 1-1.796 2.716v2.258h2.908c1.702-1.567 2.684-3.875 2.684-6.614z",
                    fill: "#4285F4",
                }
                path {
                    d: "M9 18c2.43 0 4.467-.806 5.956-2.18l-2.908-2.259c-.806.54-1.836.86-3.048.86-2.344 0-4.328-1.583-5.036-3.71H.957v2.332A8.997 8.997 0 0 0 9 18z",
                    fill: "#34A853",
                }
                path {
                    d: "M3.964 10.71A5.41 5.41 0 0 1 3.682 9c0-.593.102-1.17.282-1.71V4.958H.957A8.996 8.996 0 0 0 0 9c0 1.452.348 2.827.957 4.042l3.007-2.332z",
                    fill: "#FBBC05",
                }
                path {
                    d: "M9 3.58c1.321 0 2.508.454 3.44 1.345l2.582-2.58C13.463.891 11.426 0 9 0A8.997 8.997 0 0 0 .957 4.958L3.964 7.29C4.672 5.163 6.656 3.58 9 3.58z",
                    fill: "#EA4335",
                }
            }
            "Sign in with Google"
        }
    }
}

#[cfg(feature = "hosted")]
fn hosted_login_url(path: &str, search: &str) -> String {
    const START: &str = "/auth/google/start";
    let prefix = saturn_app_client::canvas::prefix_of(path);
    let child = if path.strip_suffix('/').unwrap_or(path) == prefix {
        prefix.strip_prefix("/c/").filter(|id| *id != "default")
    } else {
        None
    };
    let production = search
        .strip_prefix('?')
        .unwrap_or(search)
        .split('&')
        .any(|p| p == "ui-production=1");
    match (child, production) {
        (None, false) => START.to_owned(),
        (None, true) => format!("{START}?ui-production=1"),
        (Some(id), false) => format!("{START}?canvas_id={id}"),
        (Some(id), true) => format!("{START}?canvas_id={id}&ui-production=1"),
    }
}

/// True when served from `localhost` or a loopback IP; picks the login mode
/// (loopback = display-name form, anything else = Google-only).
#[cfg(feature = "hosted")]
fn is_loopback_host() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let Ok(hostname) = window.location().hostname() else {
        return false;
    };
    is_loopback_hostname(&hostname)
}

/// Loopback names as `location.hostname` reports them (IPv6 keeps brackets).
#[cfg(feature = "hosted")]
fn is_loopback_hostname(hostname: &str) -> bool {
    hostname == "localhost"
        || hostname == "127.0.0.1"
        || hostname == "0.0.0.0"
        || hostname == "[::1]"
        || hostname.starts_with("127.")
}

#[cfg(all(test, feature = "hosted"))]
mod tests {
    use super::{hosted_login_url, is_loopback_hostname};

    #[test]
    fn loopback_hostnames_pick_the_name_form() {
        for h in ["localhost", "127.0.0.1", "127.1.2.3", "0.0.0.0", "[::1]"] {
            assert!(is_loopback_hostname(h), "{h}");
        }
    }

    #[test]
    fn hosted_login_returns_to_a_home_without_forwarding_page_state() {
        for (path, search, expected) in [
            ("/", "", "/auth/google/start"),
            (
                "/",
                "?ui-production=1&config=connections",
                "/auth/google/start?ui-production=1",
            ),
            (
                "/c/child_1-/",
                "?invite=secret&ui-production=1",
                "/auth/google/start?canvas_id=child_1-&ui-production=1",
            ),
            (
                "/c/child_1-",
                "?ui-production=%31",
                "/auth/google/start?canvas_id=child_1-",
            ),
            ("/c/default/", "?ui-production=0", "/auth/google/start"),
            ("/c/%63hild/", "", "/auth/google/start"),
            ("/c/child/extra", "", "/auth/google/start"),
            ("//evil.example/c/child/", "", "/auth/google/start"),
        ] {
            assert_eq!(hosted_login_url(path, search), expected, "{path}{search}");
        }
    }

    #[test]
    fn public_hostnames_stay_google_only() {
        for h in ["saturn.example.com", "example.com", "192.168.1.10"] {
            assert!(!is_loopback_hostname(h), "{h}");
        }
    }
}

#[cfg(all(test, not(feature = "hosted")))]
mod open_tests {
    use super::{login_mode, LoginMode};

    /// Tailnet/VPN hostnames must never fall through to a Google door.
    #[test]
    fn open_builds_always_offer_the_name_form() {
        assert_eq!(login_mode(), LoginMode::NameForm);
    }
}
