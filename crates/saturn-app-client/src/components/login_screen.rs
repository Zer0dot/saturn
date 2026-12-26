use dioxus::prelude::*;

use crate::models::CurrentUserState;
use crate::net::api::{self, AuthError};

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
                    cu.sign_in(user);
                    cu.loading = false;
                }
                Err(AuthError::NameExists(taken)) => pending_existing.set(Some(taken)),
                Err(AuthError::InvalidDisplayName(msg) | AuthError::Network(msg)) => {
                    current_user.write().error = Some(msg);
                }
                Err(AuthError::Unauthorized) => {
                    current_user.write().error = Some("login rejected by server".to_string());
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
                        "Pick a name to enter the canvas."
                    }
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The display-name form is the only way in, whatever the hostname.
    #[test]
    fn login_always_offers_the_name_form() {
        fn root() -> Element {
            use_context_provider(|| Signal::new(CurrentUserState::default()));
            rsx! { LoginScreen { visible: true } }
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Display name"), "{html}");
        assert_eq!(html.matches("<button").count(), 1, "{html}");
    }
}
