//! Shared answer mechanics for a user-facing `ask_user` callback, used by both
//! the toolbar `QuestionsPanel` and the in-chat composer takeover
//! (`card/message_input.rs`). The two surfaces wrap these controls in their own
//! chrome; the submit path, credential masking, and reset discipline live here.

use dioxus::prelude::*;

use crate::models::{AskUserState, PendingSendsState, ToastState};

/// A credential ask: any `purpose` ending in `_credential` (e.g.
/// `integration_credential`, `mcp_credential`). Drives the masked input + lock
/// affordance so the user knows the field holds a secret, not public chat.
pub(crate) fn is_credential_purpose(purpose: &Option<String>) -> bool {
    purpose
        .as_deref()
        .is_some_and(|p| p.ends_with("_credential"))
}

/// Whether the current user may answer this ask. A `None` target means anyone
/// can answer; otherwise only the explicitly targeted user.
pub(crate) fn can_answer_question(target_user: &Option<String>, my_id: Option<&str>) -> bool {
    match target_user {
        None => true,
        Some(tid) => my_id == Some(tid.as_str()),
    }
}

/// Fulfill an `ask_user` callback: send `answer` as a priority message tagged
/// with `callback_id`. Pushes an optimistic chat bubble (masked for credentials
/// so the raw secret never renders), drops the question from `pending` and the
/// `deferred` set on success, and rolls the bubble back on error. No-ops on an
/// empty answer or while a send is already in flight.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_user_answer(
    mut ask_user: Signal<AskUserState>,
    mut pending_sends: Signal<PendingSendsState>,
    mut toasts: Signal<ToastState>,
    mut sending: Signal<bool>,
    agent_id: String,
    callback_id: String,
    is_credential: bool,
    answer: String,
) {
    if answer.trim().is_empty() || sending() {
        return;
    }
    sending.set(true);
    // Never put a raw secret in the optimistic bubble — it would render
    // unredacted for the whole send window. The drain matches by agent_id, so a
    // masked placeholder is safe.
    let bubble = if is_credential {
        format!("\u{1F512} {}", "\u{2022}".repeat(8))
    } else {
        answer.clone()
    };
    pending_sends
        .write()
        .messages
        .push((agent_id.clone(), bubble));
    wasm_bindgen_futures::spawn_local(async move {
        match crate::net::api::send_priority_message(&agent_id, &answer, &[], Some(&callback_id))
            .await
        {
            Ok(()) => {
                let mut st = ask_user.write();
                st.pending.retain(|q| q.callback_id != callback_id);
                st.deferred.remove(&callback_id);
            }
            Err(e) => {
                {
                    let mut ps = pending_sends.write();
                    if let Some(idx) = ps.messages.iter().position(|(id, _)| id == &agent_id) {
                        ps.messages.remove(idx);
                    }
                }
                crate::helpers::errors::report_api_error(&mut toasts, "Send reply", e);
                sending.set(false);
            }
        }
    });
}

/// The interactive answer controls for one pending question: the agent's
/// canned options (if any) + a masked-or-plain answer field + Send. Owns its
/// own draft text; `sending` is owned by the parent (shared with the parent's
/// dismiss / answer-later chrome to block double-submit).
#[component]
pub(crate) fn QuestionAnswerControls(
    agent_id: String,
    callback_id: String,
    options: Vec<String>,
    is_credential: bool,
    sending: Signal<bool>,
) -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let pending_sends = use_context::<Signal<PendingSendsState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = sending;

    // Reset per-question state on reuse. `key` doesn't force a remount of a
    // singleton (dioxus#3864), so the composer takeover (one slot whose
    // callback_id advances as questions resolve) would otherwise carry a stale
    // draft and a stuck `sending` flag into the next question.
    let mut current_cb = use_signal(String::new);
    if *current_cb.read() != callback_id {
        current_cb.set(callback_id.clone());
        reply_text.set(String::new());
        sending.set(false);
    }

    let send_answer = {
        let agent_id = agent_id.clone();
        let callback_id = callback_id.clone();
        move |answer: String| {
            submit_user_answer(
                ask_user,
                pending_sends,
                toasts,
                sending,
                agent_id.clone(),
                callback_id.clone(),
                is_credential,
                answer,
            );
        }
    };

    let send_free_text = {
        let send = send_answer.clone();
        move |_| {
            let text = reply_text.read().clone();
            send(text);
        }
    };

    // Enter sends, Shift+Enter inserts a newline — matches the MessageInput
    // convention so muscle memory carries across textareas.
    let on_keydown = {
        let send = send_answer.clone();
        move |evt: KeyboardEvent| {
            if evt.key() != Key::Enter || evt.modifiers().shift() {
                return;
            }
            evt.prevent_default();
            let text = reply_text.read().clone();
            if text.trim().is_empty() || sending() {
                return;
            }
            send(text);
        }
    };

    rsx! {
        if !options.is_empty() {
            div {
                class: "flex flex-col gap-1.5 mb-3",
                for option in options.iter() {
                    {
                        let opt_text = option.clone();
                        let send = send_answer.clone();
                        rsx! {
                            button {
                                // Background/border live in Tailwind classes (not
                                // inline `style`) so the `hover:` brighten applies
                                // — an inline background-color would win over it.
                                class: "text-left px-3 py-1.5 rounded text-xs text-cream cursor-pointer bg-amber/15 border border-amber/40 transition-colors hover:bg-amber/25 hover:border-amber/60 disabled:opacity-50 disabled:cursor-not-allowed disabled:hover:bg-amber/15",
                                disabled: sending(),
                                onclick: move |_| send(opt_text.clone()),
                                "{option}"
                            }
                        }
                    }
                }
            }
        }

        div {
            class: "flex flex-col gap-1.5",
            if is_credential {
                // `type=password` masks input; `autocomplete=new-password`
                // suppresses autofill + the "save password?" prompt;
                // `spellcheck=false` avoids red-underlining opaque tokens.
                // Single line — credentials are almost always single-line tokens.
                input {
                    r#type: "password",
                    autocomplete: "new-password",
                    spellcheck: "false",
                    class: "w-full px-2 py-1.5 rounded bg-gray-800 border border-gray-700 text-xs text-gray-200 placeholder:text-gray-500 focus:outline-none focus:border-amber font-mono",
                    placeholder: "Paste credential… (Enter to send)",
                    value: "{reply_text}",
                    disabled: sending(),
                    oninput: move |evt| reply_text.set(evt.value()),
                    onkeydown: on_keydown,
                }
            } else {
                textarea {
                    class: "w-full px-2 py-1.5 rounded bg-gray-800 border border-gray-700 text-xs text-gray-200 placeholder:text-gray-500 resize-none focus:outline-none focus:border-amber",
                    rows: "2",
                    placeholder: "Type a reply… (Enter to send, Shift+Enter for newline)",
                    value: "{reply_text}",
                    disabled: sending(),
                    oninput: move |evt| reply_text.set(evt.value()),
                    onkeydown: on_keydown,
                }
            }
            button {
                class: "self-end px-3 py-1 rounded text-xs font-medium cursor-pointer transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                class: if sending() || reply_text.read().trim().is_empty() {
                    "text-mute/60 border border-gray-700 bg-transparent"
                } else {
                    "text-bg bg-gold hover:bg-amber"
                },
                disabled: sending() || reply_text.read().trim().is_empty(),
                onclick: send_free_text,
                if sending() { "Sending…" } else { "Send" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_purpose_detection() {
        assert!(is_credential_purpose(&Some(
            "integration_credential".into()
        )));
        assert!(is_credential_purpose(&Some("mcp_credential".into())));
        assert!(!is_credential_purpose(&Some("clarify".into())));
        assert!(!is_credential_purpose(&None));
    }

    #[test]
    fn untargeted_question_answerable_by_anyone() {
        assert!(can_answer_question(&None, Some("u1")));
        assert!(can_answer_question(&None, None));
    }

    #[test]
    fn targeted_question_only_by_target() {
        assert!(can_answer_question(&Some("u1".into()), Some("u1")));
        assert!(!can_answer_question(&Some("u1".into()), Some("u2")));
        assert!(!can_answer_question(&Some("u1".into()), None));
    }
}
