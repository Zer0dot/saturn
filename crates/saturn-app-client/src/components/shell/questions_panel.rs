use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::markdown::render_markdown;
use crate::models::{
    AskUserState, CurrentUserState, PendingSendsState, ToastState, UiState, UsersState,
};

const PANEL_ID: &str = "questions-panel";
const ANCHOR_ID: &str = "questions-panel-anchor";

/// Dropdown panel anchored below the toolbar badge. Lists all pending
/// `ask_user` questions with reply UI (or read-only for targeted questions).
///
/// Uses the native HTML Popover API (`popover="auto"`): the browser handles
/// outside-click dismiss, Esc-to-close, and top-layer painting natively. The
/// toolbar badge uses `popovertarget` for free toggle. We keep
/// `ui.questions_panel_open: bool` as the source of truth and bidirectionally
/// sync — `use_effect` drives `showPopover()` / `hidePopover()` on Signal
/// change, and a `toggle` event listener mirrors browser-driven dismissal
/// back into the Signal.
#[component]
pub fn QuestionsPanel() -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();

    // The toggle listener is registered once on mount and removed on drop.
    // We use the popover element's own `toggle` event rather than a
    // window-level mousedown — the browser tells us when light-dismiss /
    // Esc has happened, no closest-selector dance needed.
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));
    let listeners_for_drop = listeners.clone();

    // Hide-only sync: when external code (e.g. GitHub-badge click in the
    // toolbar) writes `questions_panel_open = false`, call `hidePopover()`.
    //
    // **No show branch.** The panel opens only via the toolbar badge's
    // native `popovertarget` — there's no programmatic-open path. A show
    // branch here would race with native light-dismiss: when a canvas
    // click triggers light-dismiss, the toggle event fires and the canvas
    // `onmousedown` writes `ui` (panning). Those two writes can leave the
    // effect observing `signal=true, popover=closed` in a transient
    // window, and a show branch reopens the popover. Hide-only sidesteps
    // it entirely.
    use_effect(move || {
        let signal_open = ui.read().questions_panel_open;
        if signal_open {
            return;
        }
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let Some(elem) = doc.get_element_by_id(PANEL_ID) else {
            return;
        };
        let Ok(html) = elem.clone().dyn_into::<web_sys::HtmlElement>() else {
            return;
        };
        if !elem.matches(":popover-open").unwrap_or(false) {
            return;
        }
        let _ = js_sys::Reflect::get(&html, &"hidePopover".into())
            .and_then(|f| f.dyn_into::<js_sys::Function>())
            .and_then(|f| f.call0(&html));
        // Restore focus to the toolbar anchor only when focus still sits
        // inside the panel (closed by Send / programmatic close). Clicks
        // elsewhere already moved focus — don't yank it back.
        if let Some(active) = doc.active_element() {
            if matches!(active.closest(&format!("#{PANEL_ID}")), Ok(Some(_))) {
                if let Some(anchor) = doc.get_element_by_id(ANCHOR_ID) {
                    if let Ok(anchor_html) = anchor.dyn_into::<web_sys::HtmlElement>() {
                        let _ = anchor_html.focus();
                    }
                }
            }
        }
    });

    // Attach the toggle listener once. Deferred to rAF so the popover
    // element exists by the time we look it up.
    let listeners_for_init = listeners.clone();
    use_hook(move || {
        let Some(window) = web_sys::window() else {
            return;
        };
        let cb = Closure::wrap(Box::new(move || {
            let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };
            let Some(elem) = doc.get_element_by_id(PANEL_ID) else {
                return;
            };
            let target: web_sys::EventTarget = elem.into();
            let handle = add_listener(&target, "toggle", move |evt| {
                // ToggleEvent.newState = "open" | "closed". Sync Signal both
                // directions so external code can react to / drive the
                // panel state via the Signal.
                let new_state = js_sys::Reflect::get(&evt, &"newState".into())
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                if new_state == "open" {
                    let mut u = ui.write();
                    if !u.questions_panel_open {
                        u.questions_panel_open = true;
                    }
                    drop(u);
                    // Auto-focus the first reply textarea. rAF-deferred so
                    // the popover is actually painted before we focus.
                    if let Some(window) = web_sys::window() {
                        let cb = Closure::wrap(Box::new(move || {
                            let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                                return;
                            };
                            let Some(panel) = doc.get_element_by_id(PANEL_ID) else {
                                return;
                            };
                            let Ok(Some(textarea)) = panel.query_selector("textarea") else {
                                return;
                            };
                            let Ok(ta_html) = textarea.dyn_into::<web_sys::HtmlElement>() else {
                                return;
                            };
                            let _ = ta_html.focus();
                        }) as Box<dyn FnMut()>);
                        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
                        cb.forget();
                    }
                } else if new_state == "closed" {
                    let mut u = ui.write();
                    if u.questions_panel_open {
                        u.questions_panel_open = false;
                    }
                }
            });
            listeners_for_init.borrow_mut().push(handle);
        }) as Box<dyn FnMut()>);
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
        cb.forget();
    });
    use_drop(move || {
        listeners_for_drop.borrow_mut().clear();
    });

    let pending = ask_user.read().pending.clone();
    // Same font-scale knob the AgentPanel obeys (`agent_panel_font_scale`,
    // adjustable via the dev panel). Without this the QuestionsPanel stays
    // at 1.0× while the agent panel scales — visually desynced. Applied on
    // a wrapper inside the popover root so the popover's anchor + width
    // calculations stay in unscaled pixels; only the visible content scales.
    let font_scale = ui.read().agent_panel_font_scale;

    rsx! {
        div {
            id: PANEL_ID,
            popover: "auto",
            class: "fixed top-14 right-4 z-50 shadow-2xl m-0 overflow-hidden",
            // Saturn glass + hot-gold border (this popover is "active" by
            // definition — only shown when there are pending questions).
            // Aligned with files_panel (top-14, 400px wide) so swapping
            // between them doesn't shift the user's eye. `overflow-hidden`
            // on the root suppresses unwanted scrollbars; the inner body
            // has its own overflow-y-auto.
            // bottom/left explicitly cleared — native popover UA stylesheet
            // sets `inset: 0`, which combined with our fixed width pins the
            // box to the top-left in LTR (left: 0 wins over right: 1rem).
            style: "width: 400px; max-width: calc(100vw - 2rem); max-height: calc(100vh - 6rem); bottom: auto; left: auto; background-color: rgba(20,26,36,0.85); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
            span { class: "brk tl" }
            span { class: "brk tr" }
            span { class: "brk bl" }
            span { class: "brk br" }

            div {
                style: "zoom: {font_scale};",

            // Header
            div {
                class: "flex items-center justify-between px-3 py-2 border-b border-gray-700/50",
                div {
                    class: "flex items-center gap-2",
                    span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                    span {
                        class: "font-mono text-[10px] text-cream font-bold",
                        style: "letter-spacing: 0.22em;",
                        "PENDING · {pending.len()}"
                    }
                }
            }

            // Scrollable body
            div {
                class: "overflow-y-auto p-2 flex flex-col gap-2",
                style: "max-height: calc(100vh - 8rem);",

                if pending.is_empty() {
                    div {
                        class: "text-gray-500 text-xs text-center py-6",
                        "No pending questions"
                    }
                }

                for question in pending.iter() {
                    QuestionCard {
                        key: "{question.callback_id}",
                        agent_id: question.agent_id.clone(),
                        agent_title: question.agent_title.clone(),
                        callback_id: question.callback_id.clone(),
                        question: question.question.clone(),
                        options: question.options.clone(),
                        target_user: question.target_user.clone(),
                        purpose: question.purpose.clone(),
                    }
                }
            }
            } // zoom wrapper
        }
    }
}

#[component]
fn QuestionCard(
    agent_id: String,
    agent_title: String,
    callback_id: String,
    question: String,
    options: Vec<String>,
    target_user: Option<String>,
    purpose: Option<String>,
) -> Element {
    let mut ask_user = use_context::<Signal<AskUserState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let users = use_context::<Signal<UsersState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = use_signal(|| false);

    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let can_answer = match &target_user {
        None => true,
        Some(tid) => my_id.as_deref() == Some(tid.as_str()),
    };

    // Per docs/api/sse.md: any purpose ending in `_credential` is a credential
    // ask — show masked input + lock affordance so the user visually
    // confirms they're entering a real secret (not pasting it into a public
    // chat reply). Future-proof against new `*_credential` purposes Saturn
    // may add (the wire shape is intentionally a free-form string).
    let is_credential = purpose
        .as_deref()
        .is_some_and(|p| p.ends_with("_credential"));

    let aid_focus = agent_id.clone();
    let on_focus = move |_| {
        ui.write().selected_node = Some(aid_focus.clone());
    };

    let send_answer = {
        let agent_id = agent_id.clone();
        let callback_id = callback_id.clone();
        move |answer: String| {
            if answer.trim().is_empty() || sending() {
                return;
            }
            sending.set(true);
            let a_id = agent_id.clone();
            let cb_id = callback_id.clone();
            // Optimistic "Sending…" bubble in the recipient agent's chat tab.
            // The SSE echo of the priority message arrives `from: "user[:uuid]"`
            // and the HistoryView drain branch removes the matching pending
            // entry by agent_id, same path as a chat-tab textarea send.
            //
            // For a credential answer, NEVER put the raw secret in the bubble —
            // it would render unredacted in the chat for the whole send window.
            // The drain matches by agent_id, so a masked placeholder is safe.
            let bubble = if is_credential {
                format!("\u{1F512} {}", "\u{2022}".repeat(8))
            } else {
                answer.clone()
            };
            pending_sends.write().messages.push((a_id.clone(), bubble));
            wasm_bindgen_futures::spawn_local(async move {
                match crate::net::api::send_priority_message(&a_id, &answer, &[], Some(&cb_id))
                    .await
                {
                    Ok(()) => {
                        ask_user.write().pending.retain(|q| q.callback_id != cb_id);
                    }
                    Err(e) => {
                        // Roll back the optimistic bubble so the user isn't
                        // misled into thinking the reply is still in flight.
                        {
                            let mut ps = pending_sends.write();
                            if let Some(idx) = ps.messages.iter().position(|(id, _)| id == &a_id) {
                                ps.messages.remove(idx);
                            }
                        }
                        crate::helpers::errors::report_api_error(&mut toasts, "Send reply", e);
                        sending.set(false);
                    }
                }
            });
        }
    };

    let send_free_text = {
        let mut send = send_answer.clone();
        move |_| {
            let text = reply_text.read().clone();
            send(text);
        }
    };

    // Enter sends, Shift+Enter inserts a newline — matches the MessageInput
    // convention so muscle memory carries across textareas. Empty / in-flight
    // guards mirror the Send button's gate.
    let on_keydown = {
        let mut send = send_answer.clone();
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

    let target_name = target_user
        .as_ref()
        .and_then(|tid| users.read().users.get(tid).map(|u| u.display_name.clone()));

    rsx! {
        div {
            class: "bg-gray-800/80 border border-gray-700/50 rounded-lg p-3",

            // Header
            div {
                class: "flex items-center gap-2 mb-2 pb-2 border-b border-gray-700/50",
                // Saturn amber for the "ask" identity — matches the canvas
                // pending-question ring + amber-edge convention. Explicit
                // tokens (not the purple-* remap) since purple is now sky.
                span { class: "text-amber text-xs", "?" }
                span {
                    class: "text-amber font-medium text-xs cursor-pointer hover:text-gold transition-colors",
                    onclick: on_focus,
                    "{agent_title}"
                }
                span { class: "text-gray-500 text-[10px]",
                    if is_credential { "asks for a credential" } else { "asks" }
                }
                if is_credential {
                    // Visual reinforcement of the masked-input affordance —
                    // user sees the lock before they paste, so the secret
                    // identity of the field is unambiguous.
                    span {
                        class: "text-amber text-xs",
                        title: "Credential ask — input will be masked",
                        "\u{1F512}"
                    }
                }
                if can_answer {
                    button {
                        class: "ml-auto text-gray-500 hover:text-gray-200 text-sm leading-none px-1 disabled:opacity-50 disabled:cursor-not-allowed",
                        title: "Dismiss (sends \"User declined to answer.\")",
                        disabled: sending(),
                        onclick: {
                            let mut send = send_answer.clone();
                            move |_| send("User declined to answer.".into())
                        },
                        "\u{00D7}"
                    }
                }
            }

            // Question body
            div {
                class: "text-gray-200 text-xs mb-3 break-words",
                {render_markdown(&question)}
            }

            if can_answer {
                if !options.is_empty() {
                    div {
                        class: "flex flex-col gap-1.5 mb-3",
                        for option in options.iter() {
                            {
                                let opt_text = option.clone();
                                let mut send = send_answer.clone();
                                rsx! {
                                    button {
                                        class: "text-left px-3 py-1.5 rounded text-xs text-cream transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                                        style: "background-color: rgba(232,154,60,0.12); border: 1px solid rgba(232,154,60,0.4);",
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
                        // `type=password` masks input by default (browser
                        // renders bullets); `autocomplete=new-password`
                        // suppresses both autofill from prior saved entries
                        // AND the "save password?" prompt; `spellcheck=false`
                        // avoids red-underlining long opaque tokens. Single
                        // line — credentials are almost always single-line
                        // tokens (API keys, OAuth secrets). Multi-line cases
                        // (PEM keys, certs) currently unsupported.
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
                        class: "self-end px-3 py-1 rounded text-xs font-medium transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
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
            } else {
                div {
                    class: "text-amber/70 text-[10px] italic",
                    if let Some(ref name) = target_name {
                        "{name} is being asked"
                    } else {
                        "Another user is being asked"
                    }
                }
            }
        }
    }
}
