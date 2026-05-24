use dioxus::prelude::*;

use crate::models::CurrentUserState;
use crate::net::api::{self, AuthError};

/// Full-screen login overlay. Always rendered, but hidden via the `visible`
/// prop when a user is authenticated — uses the project's "always-render +
/// display toggle" pattern (see CLAUDE.md) to avoid Dioxus 0.7 VDOM crashes
/// from conditional component mount/unmount.
///
/// Posts a display name to Saturn `/login`, which sets the `ams_session` cookie
/// (handled automatically by the browser). On success, the new `User` is
/// written into `CurrentUserState` and the bootstrap effect in `App` fires.
///
/// MVP shape: single text input + Continue button. No OAuth, no password.
/// Authoritative cookie lifecycle is on Saturn — we just collect a name.
#[component]
pub fn LoginScreen(visible: bool) -> Element {
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut display_name = use_signal(String::new);
    let mut submitting = use_signal(|| false);

    // Read the latest error from CurrentUserState (set by failed submit attempts).
    let error = current_user.read().error.clone();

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
                    // Shouldn't happen for /login but handle defensively
                    current_user.write().error =
                        Some("login rejected by server".to_string());
                }
                Err(AuthError::Network(msg)) => {
                    current_user.write().error = Some(msg);
                }
            }
            submitting.set(false);
        });
    };

    let button_label = if submitting() { "Signing in..." } else { "Continue" };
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
                        "Saturn App"
                    }
                    p {
                        class: "text-xs text-gray-400",
                        "Pick a display name to enter the canvas. No password — your name is your identity for this session."
                    }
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
                        autofocus: true,
                        maxlength: "64",
                        value: "{display_name}",
                        oninput: move |evt| display_name.set(evt.value()),
                    }
                    if let Some(err) = error {
                        div {
                            class: "text-xs text-red-400",
                            "{err}"
                        }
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
        }
    }
}

