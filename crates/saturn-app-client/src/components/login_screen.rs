use dioxus::prelude::*;

use crate::models::CurrentUserState;
use crate::net::api::{self, AuthError};

/// Full-screen login overlay. Always rendered, but hidden via the `visible`
/// prop when a user is authenticated — uses the project's "always-render +
/// display toggle" pattern (see CLAUDE.md) to avoid Dioxus 0.7 VDOM crashes
/// from conditional component mount/unmount.
///
/// Two paths:
/// - **Production (Google OAuth via the edge):** clicking "Sign in with Google"
///   does a full-page navigation to `/auth/google/start` on the edge service.
///   The edge mints the same HMAC session cookie the runtime + viz-server
///   already verify, then redirects to `/`.
/// - **Local dev (no edge):** a display-name form posts to Saturn `/login`,
///   which mints the same cookie shape. Visible only when the page is served
///   from a loopback hostname (`localhost` / `127.*`) so the field doesn't
///   clutter the production sign-in.
#[component]
pub fn LoginScreen(visible: bool) -> Element {
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut display_name = use_signal(String::new);
    let mut submitting = use_signal(|| false);

    let error = current_user.read().error.clone();
    let dev_mode = is_loopback_host();

    let mut submit = move || {
        let name = display_name.read().trim().to_string();
        if name.is_empty() || submitting() {
            return;
        }
        submitting.set(true);
        current_user.write().error = None;
        let tz = crate::helpers::timezone::browser_timezone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::login(&name, tz.as_deref()).await {
                Ok(user) => {
                    let mut cu = current_user.write();
                    cu.user = Some(user);
                    cu.error = None;
                    cu.loading = false;
                }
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

    let google_signin = move |_evt: Event<MouseData>| {
        if let Some(window) = web_sys::window() {
            let _ = window.location().set_href("/auth/google/start");
        }
    };

    let button_label = if submitting() {
        "Signing in..."
    } else {
        "Continue"
    };
    let button_disabled = submitting() || display_name.read().trim().is_empty();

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
                        "Sign in to enter the canvas."
                    }
                }
                button {
                    class: "w-full flex items-center justify-center gap-2 bg-white hover:bg-gray-100 text-bg text-sm font-medium rounded px-4 py-2 transition-colors",
                    onclick: google_signin,
                    // Inline Google "G" mark — avoids a network fetch for an
                    // asset on the login screen.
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
                // Only surface the dev-mode name form on loopback hosts. Keeps
                // dev.sh / run.sh ergonomic without cluttering the public UI.
                if dev_mode {
                    div {
                        class: "flex items-center gap-2 text-[10px] uppercase tracking-wider text-gray-500",
                        div { class: "flex-1 h-px bg-gray-700" }
                        span { "local dev" }
                        div { class: "flex-1 h-px bg-gray-700" }
                    }
                    form {
                        class: "flex flex-col gap-3",
                        onsubmit: move |evt| {
                            evt.prevent_default();
                            submit();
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

/// `true` when the page is served from `localhost` or a loopback IP.
/// Used to show the dev-mode display-name form. Anywhere else (production,
/// LAN, ngrok, fly.dev) the form stays hidden — production uses Google only.
fn is_loopback_host() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let Ok(hostname) = window.location().hostname() else {
        return false;
    };
    hostname == "localhost"
        || hostname == "127.0.0.1"
        || hostname == "0.0.0.0"
        || hostname.starts_with("127.")
}
