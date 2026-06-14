use dioxus::prelude::*;

use crate::models::{CurrentUserState, ToastKind, ToastState, UsersState};

// ============================================================================
// Display name rename — for users who landed with the Saturn-side
// `user-<8hex>` fallback (cookie value collided with an existing user/agent
// title at first sign-in) and want a real name.
// ============================================================================

#[component]
pub fn DisplayNameSection() -> Element {
    let mut current_user = use_context::<Signal<CurrentUserState>>();
    let mut users = use_context::<Signal<UsersState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut input = use_signal(|| {
        current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_default()
    });
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    // Track the current user's name in a signal so we can detect external
    // changes (another tab renamed; or the initial /me fetch landed after
    // first render) and reseed the input. Without this, the input freezes
    // on its first value forever.
    let mut seeded_for = use_signal(|| None::<String>);
    let live_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| u.display_name.clone());
    if seeded_for() != live_name {
        if let Some(ref n) = live_name {
            input.set(n.clone());
        }
        seeded_for.set(live_name.clone());
    }

    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Pick a name.".into()));
            return;
        }
        let current_name = current_user
            .read()
            .user
            .as_ref()
            .map(|u| u.display_name.clone())
            .unwrap_or_default();
        if value == current_name {
            // No-op; don't pester the server.
            return;
        }
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match crate::net::api::set_display_name(&value).await {
                Ok(user) => {
                    let new_name = user.display_name.clone();
                    let user_id = user.id.clone();
                    // Mirror into UsersState so anything resolving by id
                    // (sender attribution, asked-questions panel) sees the
                    // new name without a reload. There's no SSE event for
                    // display-name updates today; other users' views go
                    // stale until they refetch /users.
                    if let Ok(mut us) = users.try_write() {
                        us.users.insert(user_id, user.clone());
                    }
                    if let Ok(mut cu) = current_user.try_write() {
                        cu.user = Some(user);
                    }
                    toasts
                        .write()
                        .push(ToastKind::Success, format!("Renamed to {new_name}"));
                }
                Err(e) => {
                    let friendly = friendly_rename_error(&e);
                    if let Ok(mut em) = error_msg.try_write() {
                        *em = Some(friendly);
                    }
                    web_sys::console::warn_1(&format!("set_display_name failed: {e}").into());
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Display Name"
            }
            p {
                class: "text-xs text-gray-500",
                "What other users on this canvas see. Agents may reference you by this name."
            }
            div {
                class: "flex gap-2",
                input {
                    r#type: "text",
                    autocomplete: "off",
                    spellcheck: "false",
                    maxlength: "64",
                    class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                    value: "{input.read()}",
                    oninput: move |evt| input.set(evt.value()),
                    onkeydown: move |evt: KeyboardEvent| {
                        if evt.key() == Key::Enter {
                            evt.prevent_default();
                            do_save();
                        }
                    },
                }
                button {
                    class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50 flex-shrink-0",
                    class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving(),
                    onclick: move |_| do_save(),
                    if saving() { "Saving…" } else { "Save" }
                }
            }
            if let Some(ref err) = *error_msg.read() {
                p { class: "text-xs text-red-400", "{err}" }
            }
        }
    }
}

fn friendly_rename_error(err: &crate::net::api::AuthError) -> String {
    use crate::net::api::AuthError;
    match err {
        AuthError::Unauthorized => "Session expired — refresh the page and sign in again.".into(),
        AuthError::InvalidDisplayName(msg) => {
            // Saturn returns the structured error body; surface it verbatim
            // (it's already user-readable per docs/api/http.md). Catches
            // both `invalid_display_name` (400) and `name_collision` (409).
            msg.clone()
        }
        AuthError::Network(_) => "Couldn't save — try again.".into(),
    }
}
