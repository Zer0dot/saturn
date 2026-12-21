//! Shared answer mechanics for a user-facing `ask_user` callback, used by both
//! the toolbar `QuestionsPanel` and the in-chat composer takeover. Each surface
//! wraps its own chrome; the submit path, masking, and reset live here.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::helpers::format::truncate_text;
use crate::helpers::markdown::{markdown_to_plain, render_markdown, render_markdown_inert};
use crate::models::{AskUserState, GithubCanGrant, PendingSendsState, SubQuestion, ToastState};

mod stepper;
pub(crate) use stepper::*;

/// The answer the Dismiss button submits. Sent verbatim even for a batched ask;
/// the runtime detects the non-array shape and applies it to every sub-question.
pub(crate) const DECLINE_ANSWER: &str = "User declined to answer.";

/// Serialize a batched ask's answers into the wire payload Saturn expects: a
/// JSON array of `{"question","answer"}` objects in the batch's order, framed
/// by the runtime into one combined CallbackResponse.
pub(crate) fn build_batched_answer_payload(subs: &[SubQuestion], answers: &[String]) -> String {
    let pairs: Vec<serde_json::Value> = subs
        .iter()
        .enumerate()
        .map(|(i, sub)| {
            serde_json::json!({
                "question": sub.question,
                "answer": answers.get(i).map(String::as_str).unwrap_or(""),
            })
        })
        .collect();
    serde_json::Value::Array(pairs).to_string()
}

/// The agent's question text, markdown-rendered. Every surface that shows a
/// question body routes it here, so they render and space it identically.
#[component]
pub(crate) fn QuestionText(
    text: String,
    class: String,
    /// Inside a button: links render as text, nothing nested is clickable.
    #[props(default)]
    inert: bool,
) -> Element {
    let body = if inert {
        render_markdown_inert(&text)
    } else {
        render_markdown(&text)
    };
    rsx! {
        // Trailing paragraph margin dropped: the wrapper owns the gap below.
        div { class: "{class} [&>*:last-child]:mb-0", {body} }
    }
}

/// Progress-chip label: markdown flattened first, so a chip never shows raw
/// `**`/backtick syntax and the truncation budget counts visible characters.
pub(crate) fn chip_label(question: &str) -> String {
    truncate_text(&markdown_to_plain(question), 16)
}

/// Offset cream ring marking the current chip / keyboard-highlighted option —
/// readable even on the gold answered fill, where a gold border vanishes.
/// Explicit reset: an empty style string doesn't reliably clear a prior inline
/// box-shadow on reconcile.
fn highlight_ring_style(highlighted: bool) -> &'static str {
    if highlighted {
        "box-shadow: 0 0 0 1px var(--color-bg), 0 0 0 3px var(--color-cream);"
    } else {
        "box-shadow: none;"
    }
}

/// A credential ask: any `purpose` ending in `_credential`. Drives the masked
/// input + lock affordance so the user knows the field holds a secret.
pub(crate) fn is_credential_purpose(purpose: &Option<String>) -> bool {
    purpose
        .as_deref()
        .is_some_and(|p| p.ends_with("_credential"))
}

/// Suppress approval while checking a repo grant or after an explicit denial.
pub(crate) fn withheld_options(
    purpose: Option<&str>,
    options: &[String],
    can_grant: GithubCanGrant,
) -> Vec<String> {
    if purpose != Some(crate::net::github_grant::PURPOSE)
        || !matches!(can_grant, GithubCanGrant::Checking | GithubCanGrant::Denied)
    {
        return Vec::new();
    }
    options
        .iter()
        .filter(|option| option.trim().eq_ignore_ascii_case("approve"))
        .cloned()
        .collect()
}

/// Whether `answer` picks a withheld option, read as the server reads answers
/// (trimmed, case-insensitive).
pub(crate) fn is_withheld(answer: &str, withheld: &[String]) -> bool {
    withheld
        .iter()
        .any(|option| option.trim().eq_ignore_ascii_case(answer.trim()))
}

/// The focused element, or None when focus rests nowhere.
fn active_element() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
}

pub(crate) fn focus_element(el: Option<web_sys::Element>) {
    if let Some(el) = el.and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok()) {
        let _ = el.focus();
    }
}

/// `<body>` is where focus lands after the focused node unmounts — treated as
/// "focus rests nowhere", not as another control holding it.
fn is_body(el: &web_sys::Element) -> bool {
    el.tag_name().eq_ignore_ascii_case("body")
}

/// How many mounted batch steppers are currently on screen. Single-question
/// cards carry no marker and never contend for a keypress.
fn visible_stepper_count() -> usize {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return 0;
    };
    let Ok(roots) = doc.query_selector_all("[data-stepper-root]") else {
        return 0;
    };
    (0..roots.length())
        .filter_map(|i| roots.item(i))
        .filter_map(|n| n.dyn_into::<web_sys::Element>().ok())
        .filter(surface_on_screen)
        .count()
}

/// Whether the surface is actually on screen, measured against the viewport.
fn surface_on_screen(root: &web_sys::Element) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let (Ok(w), Ok(h)) = (window.inner_width(), window.inner_height()) else {
        return false;
    };
    let (Some(w), Some(h)) = (w.as_f64(), h.as_f64()) else {
        return false;
    };
    let r = root.get_bounding_client_rect();
    rect_on_screen(r.left(), r.top(), r.right(), r.bottom(), w, h)
}

pub(crate) enum UserAnswer {
    Submit(String),
    Decline,
}

/// Shared tail of a callback reply: optimistic priority bubble, then `request`;
/// success clears the pending ask, failure marks the bubble and frees the claim.
#[allow(clippy::too_many_arguments)]
fn send_callback_reply(
    mut ask_user: Signal<AskUserState>,
    mut pending_sends: Signal<PendingSendsState>,
    mut toasts: Signal<ToastState>,
    mut sending: Signal<bool>,
    agent_id: String,
    callback_id: String,
    bubble: String,
    request: impl std::future::Future<Output = Result<(), String>> + 'static,
) {
    // Priority send: never queued, so executing-at-send is irrelevant.
    let send_id = pending_sends.write().push(agent_id, bubble, true, false);
    wasm_bindgen_futures::spawn_local(async move {
        match request.await {
            Ok(()) => ask_user.write().remove_pending(&callback_id),
            Err(e) => {
                pending_sends.write().mark_failed(send_id);
                ask_user.write().release_submit(&callback_id);
                crate::helpers::errors::report_api_error(&mut toasts, "Send reply", e);
                // `sending` belongs to the parent card: closing it mid-send
                // drops the storage while this task still resolves.
                if let Ok(mut s) = sending.try_write() {
                    *s = false;
                }
            }
        }
    });
}

/// Fulfill an `ask_user` callback: sends `answer` as a priority message
/// tagged with `callback_id`, with an optimistic bubble (masked for
/// credentials) that rolls back on error. No-ops on empty answer or mid-send.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_user_answer(
    mut ask_user: Signal<AskUserState>,
    pending_sends: Signal<PendingSendsState>,
    toasts: Signal<ToastState>,
    mut sending: Signal<bool>,
    agent_id: String,
    callback_id: String,
    is_credential: bool,
    answer: UserAnswer,
) {
    let (answer, decline) = match answer {
        UserAnswer::Submit(answer) => (answer, false),
        UserAnswer::Decline => (DECLINE_ANSWER.into(), true),
    };
    if answer.trim().is_empty() || sending() {
        return;
    }
    // Cross-instance dedup: claim the callback so a keypress reaching both the
    // toolbar panel and composer takeover (independent `sending` flags) only
    // POSTs once; a lost claim means a sibling already owns this send.
    if !ask_user.write().claim_submit(&callback_id) {
        return;
    }
    sending.set(true);
    // Never put a raw secret in the optimistic bubble; the finalized row is
    // reframed/redacted server-side, so the drain's unmatched-row fallback
    // (not text equality) releases this bubble.
    let bubble = if is_credential && !decline {
        format!("\u{1F512} {}", "\u{2022}".repeat(8))
    } else {
        answer.clone()
    };
    send_callback_reply(
        ask_user,
        pending_sends,
        toasts,
        sending,
        agent_id.clone(),
        callback_id.clone(),
        bubble,
        async move {
            if is_credential && decline {
                crate::net::api::decline_credential(&agent_id, &callback_id).await
            } else {
                crate::net::api::send_priority_message(&agent_id, &answer, &[], Some(&callback_id))
                    .await
            }
        },
    );
}

/// The interactive answer controls for one pending question: canned options
/// (if any) + a masked-or-plain answer field + Send. Owns its draft text;
/// `sending` is owned by the parent (shared to block double-submit).
#[component]
pub(crate) fn QuestionAnswerControls(
    agent_id: String,
    callback_id: String,
    options: Vec<String>,
    is_credential: bool,
    sending: Signal<bool>,
    #[props(default)] purpose: Option<String>,
) -> Element {
    let grant_status = try_use_context::<crate::net::github_grant::GithubGrantStatus>();
    let can_grant = grant_status.map(|status| status.read()).unwrap_or_default();
    let withheld = withheld_options(purpose.as_deref(), &options, can_grant);
    let ask_user = use_context::<Signal<AskUserState>>();
    let pending_sends = use_context::<Signal<PendingSendsState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = sending;
    // Free-text box starts collapsed behind "Other" when options exist.
    let mut other_open = use_signal(|| false);

    // Reset per-question state on reuse: `key` doesn't force a remount of a
    // singleton component, so a stale draft/`sending` flag would otherwise
    // carry into the next question.
    let mut current_cb = use_signal(String::new);
    if *current_cb.read() != callback_id {
        current_cb.set(callback_id.clone());
        reply_text.set(String::new());
        other_open.set(false);
        sending.set(false);
    }

    let has_options = !options.is_empty();
    let other_open_now = other_open();
    let show_free_text = free_text_visible(options.len(), other_open_now, false);

    let send_answer = {
        let agent_id = agent_id.clone();
        let callback_id = callback_id.clone();
        let options = options.clone();
        move |answer: String| {
            let can_grant = grant_status.map(|status| status.peek()).unwrap_or_default();
            let withheld = withheld_options(purpose.as_deref(), &options, can_grant);
            if is_withheld(&answer, &withheld) {
                return;
            }
            submit_user_answer(
                ask_user,
                pending_sends,
                toasts,
                sending,
                agent_id.clone(),
                callback_id.clone(),
                is_credential,
                UserAnswer::Submit(answer),
            );
        }
    };

    // Nothing to send: empty, or a typed withheld option.
    let unsendable = {
        let withheld = withheld.clone();
        move |text: &str| text.trim().is_empty() || is_withheld(text, &withheld)
    };
    let free_text_blocked = sending() || unsendable(&reply_text.read());

    let send_free_text = {
        let send = send_answer.clone();
        let unsendable = unsendable.clone();
        move |_| {
            let text = reply_text.read().clone();
            if !unsendable(&text) {
                send(text);
            }
        }
    };

    // Enter sends, Shift+Enter inserts a newline (matches MessageInput).
    let on_keydown = {
        let send = send_answer.clone();
        move |evt: KeyboardEvent| {
            if evt.key() != Key::Enter {
                return;
            }
            let text = reply_text.read().clone();
            let outcome = enter_outcome(
                evt.modifiers().shift(),
                evt.is_auto_repeating(),
                unsendable(&text),
                sending(),
            );
            if outcome.prevent {
                evt.prevent_default();
            }
            if !outcome.act {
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
                        let option_withheld = is_withheld(option, &withheld);
                        rsx! {
                            button {
                                // Background/border in Tailwind classes, not inline
                                // `style` — an inline color would beat `hover:`.
                                // `answer-option` is a focus marker for the panel
                                // auto-focus selector, not a style class.
                                class: "answer-option text-left px-3 py-1.5 rounded text-xs text-cream cursor-pointer bg-amber/15 border border-amber/40 transition-colors hover:bg-amber/25 hover:border-amber/60 disabled:opacity-50 disabled:cursor-not-allowed disabled:hover:bg-amber/15",
                                disabled: sending() || option_withheld,
                                onclick: move |_| send(opt_text.clone()),
                                QuestionText { text: option.clone(), class: String::new(), inert: true }
                            }
                        }
                    }
                }
                button {
                    class: "answer-option text-left px-3 py-1.5 rounded text-xs text-cream cursor-pointer bg-amber/15 border border-dashed transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                    class: if other_open_now {
                        "border-amber"
                    } else {
                        "border-amber/40 hover:bg-amber/25 hover:border-amber/60 disabled:hover:bg-amber/15"
                    },
                    disabled: sending(),
                    onclick: move |_| other_open.set(true),
                    "Other…"
                }
            }
        }

        if show_free_text {
            div {
                class: "flex flex-col gap-1.5",
                if is_credential {
                    // password masks input; new-password suppresses autofill/save
                    // prompts; spellcheck=false avoids underlining opaque tokens.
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
                        placeholder: if has_options {
                            "Type your own answer… (Enter to send)"
                        } else {
                            "Type a reply… (Enter to send, Shift+Enter for newline)"
                        },
                        value: "{reply_text}",
                        disabled: sending(),
                        // Focus only when the box appeared via "Other" — a panel
                        // opening on a text question must not steal focus.
                        onmounted: move |evt: MountedEvent| {
                            if has_options {
                                focus_element(evt.downcast::<web_sys::Element>().cloned());
                            }
                        },
                        oninput: move |evt| reply_text.set(evt.value()),
                        onkeydown: on_keydown,
                    }
                }
                button {
                    class: "self-end px-3 py-1 rounded text-xs font-medium cursor-pointer transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                    class: if free_text_blocked {
                        "text-mute/60 border border-gray-700 bg-transparent"
                    } else {
                        "text-bg bg-gold hover:bg-amber"
                    },
                    disabled: free_text_blocked,
                    onclick: send_free_text,
                    if sending() { "Sending…" } else { "Send" }
                }
            }
        }
    }
}

/// Submit a batched ask's combined answer: one priority message tagged with
/// the batch `callback_id`, carrying the JSON `[{question,answer}, …]`
/// payload. No masking branch — batches never carry a credential purpose.
fn submit_batched_answer(
    mut ask_user: Signal<AskUserState>,
    pending_sends: Signal<PendingSendsState>,
    toasts: Signal<ToastState>,
    mut sending: Signal<bool>,
    batch: Batch,
) {
    if sending() {
        return;
    }
    // Cross-instance dedup (see `submit_user_answer`): both mounted instances
    // have their own keydown listener, so one Enter could fire two submits.
    if !ask_user.write().claim_submit(&batch.callback_id) {
        return;
    }
    sending.set(true);
    let payload = build_batched_answer_payload(&batch.subs, &batch.answers);
    // Summary bubble, not raw JSON; the finalized row is a framed Q/A block,
    // so the drain's unmatched-row fallback releases it, not text equality.
    let bubble = format!("Answered {} questions", batch.subs.len());
    let Batch {
        agent_id,
        callback_id,
        ..
    } = batch;
    send_callback_reply(
        ask_user,
        pending_sends,
        toasts,
        sending,
        agent_id.clone(),
        callback_id.clone(),
        bubble,
        async move {
            crate::net::api::send_priority_message(&agent_id, &payload, &[], Some(&callback_id))
                .await
        },
    );
}

/// Runs a user step on the live batch and moves any focus request it makes
/// into `focus`, which the render never reads, so focusing can't re-render.
/// `try_*` so a window listener firing mid-unmount returns `None`.
fn user_step<R>(
    mut batch: Signal<Batch>,
    mut focus: Signal<bool>,
    step: impl FnOnce(&mut Batch) -> R,
) -> Option<R> {
    let mut b = batch.try_write().ok()?;
    let out = step(&mut b);
    let wants_focus = std::mem::take(&mut b.focus_pending);
    drop(b);
    if wants_focus {
        if let Ok(mut f) = focus.try_write() {
            *f = true;
        }
    }
    Some(out)
}

/// One selectable answer slot in the batch stepper: a real option or the
/// trailing dashed "Other" escape. `selected` fills gold, `highlighted` adds the
/// keyboard ring; `on_select` fires the parent's commit path with `index`.
#[component]
fn OptionButton(
    index: usize,
    label: String,
    selected: bool,
    highlighted: bool,
    dashed: bool,
    disabled: bool,
    on_select: EventHandler<usize>,
    on_focus: EventHandler<usize>,
) -> Element {
    let state_class = if selected {
        "text-bg bg-gold border-gold"
    } else if highlighted {
        if dashed {
            "text-cream bg-amber/15 border-amber border-dashed"
        } else {
            "text-cream bg-amber/15 border-amber"
        }
    } else if dashed {
        "text-cream bg-amber/15 border-amber/40 border-dashed hover:bg-amber/25 hover:border-amber/60"
    } else {
        "text-cream bg-amber/15 border-amber/40 hover:bg-amber/25 hover:border-amber/60"
    };
    rsx! {
        button {
            // `answer-option` is the panel's auto-focus marker, not a style class.
            class: "answer-option text-left px-3 py-1.5 rounded text-xs cursor-pointer border transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
            class: "{state_class}",
            style: highlight_ring_style(highlighted),
            // Lookup key for focus-follows-highlight and for Enter ownership.
            "data-batch-slot": "{index}",
            // Reopening the panel refocuses the highlight, not slot 0.
            "data-batch-current": "{highlighted}",
            disabled,
            onclick: move |_| on_select.call(index),
            onfocusin: move |_| on_focus.call(index),
            QuestionText { text: label.clone(), class: String::new(), inert: true }
        }
    }
}

/// One-at-a-time stepper for a batched `ask_user` (2+ questions, one callback).
/// Chips + Left/Right navigate freely; answering advances to the next open
/// question; once all are answered the batch submits as ONE combined response.
#[component]
pub(crate) fn BatchedQuestionForm(
    agent_id: String,
    callback_id: String,
    sub_questions: Vec<SubQuestion>,
    sending: Signal<bool>,
) -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let pending_sends = use_context::<Signal<PendingSendsState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let mut sending = sending;

    let mut batch =
        use_signal(|| Batch::new(agent_id.clone(), callback_id.clone(), sub_questions.clone()));
    let mut focus_pending = use_signal(|| false);
    // The parent's flag outlives a sent question; a new batch starts unsent.
    use_hook(|| sending.set(false));
    // The form is a reused singleton: reset everything on callback change.
    if batch.peek().callback_id != callback_id {
        batch.set(Batch::new(
            agent_id.clone(),
            callback_id.clone(),
            sub_questions.clone(),
        ));
        focus_pending.set(false);
        sending.set(false);
    }
    // Captured on mount; the window listener gates on its visibility and focus.
    let mut root_el = use_signal(|| None::<web_sys::Element>);

    let n = sub_questions.len();
    let cur = batch.peek().current.min(n.saturating_sub(1));
    // Call sites gate on len > 1; render nothing rather than panic if that changes.
    let Some(cur_sub) = sub_questions.get(cur) else {
        return rsx! {};
    };
    // Re-seed the highlight when the visible question changes: land on the
    // already-selected option (or "Other" for a custom answer), else the first.
    if batch.peek().hl_question != cur {
        let mut b = batch.write();
        let answer = b.answers.get(cur).cloned().unwrap_or_default();
        b.hl_question = cur;
        b.highlighted = default_highlight(&cur_sub.options, &answer);
    }
    let (answers, highlighted, other_flag) = {
        let b = batch.read();
        let other_flag = b.other_open.get(cur).copied().unwrap_or(false);
        (b.answers.clone(), b.highlighted, other_flag)
    };
    let cur_answer = answers.get(cur).cloned().unwrap_or_default();
    let n_opts = cur_sub.options.len();
    let hl = clamp_highlight(highlighted, option_slot_count(n_opts));
    let custom_answer = is_other_answer(&cur_answer, &cur_sub.options);
    let show_free_text = free_text_visible(n_opts, other_flag, custom_answer);
    // No other gaps left → answering the current question submits, not advances.
    let is_last_gate = answers
        .iter()
        .enumerate()
        .all(|(i, a)| i == cur || is_answered(a));

    // `try_*` so the long-lived window listener can act on the live batch even
    // mid-unmount, where dropped storage returns early.
    let advance = move || {
        if sending.try_read().map(|s| *s).unwrap_or(true) {
            return;
        }
        let done = user_step(batch, focus_pending, |b| b.advance().then(|| b.clone()));
        if let Some(Some(done)) = done {
            submit_batched_answer(ask_user, pending_sends, toasts, sending, done);
        }
    };
    // One select path for clicks and keyboard Enter.
    let select = move |index: usize, via_keyboard: bool| {
        if sending.try_read().map(|s| *s).unwrap_or(true) {
            return;
        }
        if user_step(batch, focus_pending, |b| b.select(index, via_keyboard)) == Some(true) {
            advance();
        }
    };

    // Window-level keydown (not onkeydown) so it fires even after focus leaves
    // the subtree. On unmount the storage drops while a queued browser
    // callback can still fire, hence `try_*` throughout.
    let listener = use_hook(|| Rc::new(RefCell::new(None::<ListenerHandle>)));
    use_effect({
        let listener = listener.clone();
        move || {
            if listener.borrow().is_some() {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            let handle = add_listener(&window.into(), "keydown", move |evt| {
                let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() else {
                    return;
                };
                let focus = active_element();
                let target_tag = kev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .map(|el| el.tag_name());
                let focus_tag = focus.as_ref().map(|el| el.tag_name());
                let editable = editable_key_origin(target_tag.as_deref(), focus_tag.as_deref());
                let Ok(is_option) = batch.try_read().map(|b| !b.options().is_empty()) else {
                    return;
                };
                let focus_at_body = focus.as_ref().map(is_body).unwrap_or(true);
                // Enter belongs to a focused chip/Next/Dismiss, not the stepper.
                let enter_targets_slot = focus_at_body
                    || focus
                        .as_ref()
                        .is_some_and(|el| matches!(el.closest("[data-batch-slot]"), Ok(Some(_))));
                // Decided before measuring anything: most keydowns in the app
                // are not ours, and the gates below cost layout.
                let Some(key) = stepper_key_outcome(
                    &kev.key(),
                    editable,
                    is_option,
                    enter_targets_slot,
                    kev.default_prevented(),
                ) else {
                    return;
                };
                let Ok(Some(root)) = root_el.try_read().map(|g| (*g).clone()) else {
                    return;
                };
                let focus_inside = focus.as_ref().is_some_and(|el| root.contains(Some(el)));
                let outcome = stepper_key_gate(
                    kev.repeat(),
                    surface_on_screen(&root),
                    focus_at_body,
                    focus_inside,
                    visible_stepper_count,
                );
                if outcome.prevent {
                    kev.prevent_default();
                }
                if !outcome.act {
                    return;
                }
                if let Some(Some(slot)) = user_step(batch, focus_pending, |b| b.on_key(key)) {
                    select(slot, true);
                }
            });
            *listener.borrow_mut() = Some(handle);
        }
    });
    use_drop(move || {
        listener.borrow_mut().take();
    });

    // Real DOM focus follows the highlight, so the ring is never painted while
    // focus rests on <body>. The flag keeps this from self-triggering.
    use_effect(move || {
        if !focus_pending() {
            return;
        }
        focus_pending.set(false);
        let Some(root) = root_el.read().clone() else {
            return;
        };
        // Never pull focus into an unseen surface: a closed popover and a parked
        // agent drawer both stay mounted.
        if !surface_on_screen(&root) {
            return;
        }
        let target = batch.read().focus_target();
        let selector = match target {
            FocusTarget::FreeText => "textarea".to_string(),
            FocusTarget::Slot(i) => format!("[data-batch-slot=\"{i}\"]"),
            FocusTarget::None => return,
        };
        focus_element(root.query_selector(&selector).ok().flatten());
    });

    // Enter commits + advances (same path and guards as the Next/Send button);
    // Shift+Enter falls through to a newline.
    let on_textarea_keydown = move |evt: KeyboardEvent| {
        if evt.key() != Key::Enter {
            return;
        }
        let empty = !batch
            .read()
            .answers
            .get(cur)
            .is_some_and(|a| is_answered(a));
        let outcome = enter_outcome(
            evt.modifiers().shift(),
            evt.is_auto_repeating(),
            empty,
            sending(),
        );
        if outcome.prevent {
            evt.prevent_default();
        }
        if outcome.act {
            advance();
        }
    };
    let on_select = move |idx: usize| {
        // Sync the highlight so mouse + keyboard agree.
        batch.write().highlighted = idx;
        select(idx, false);
    };
    let on_focus = move |idx: usize| {
        if batch.read().highlighted != idx {
            batch.write().highlighted = idx;
        }
    };

    rsx! {
        div {
            class: "flex flex-col gap-3",
            // Marks this instance for the visible-stepper count that decides
            // which form a keypress belongs to while focus rests on <body>.
            "data-stepper-root": "1",
            onmounted: move |evt: MountedEvent| {
                root_el.set(evt.downcast::<web_sys::Element>().cloned());
            },

            // Key sits directly on the looped button so Dioxus reconciles by key.
            div {
                class: "flex flex-wrap gap-1.5 mb-2",
                for (idx, sub) in sub_questions.iter().enumerate() {
                    button {
                        key: "{idx}",
                        class: "flex items-center gap-1.5 px-2 py-0.5 rounded text-[10px] border transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed",
                        class: if answers.get(idx).is_some_and(|a| is_answered(a)) {
                            "text-bg bg-gold border-gold"
                        } else if idx == cur {
                            "text-cream bg-amber/15 border-amber/40"
                        } else {
                            "text-mute border-gray-700 bg-transparent"
                        },
                        style: highlight_ring_style(idx == cur),
                        // Only sending locks chips; submission is gated elsewhere.
                        disabled: sending(),
                        onclick: move |_| {
                            user_step(batch, focus_pending, |b| b.step_to(idx));
                        },
                        span {
                            class: "font-mono",
                            if answers.get(idx).is_some_and(|a| is_answered(a)) {
                                "\u{2713}"
                            } else {
                                "{idx + 1}"
                            }
                        }
                        span { "{chip_label(&sub.question)}" }
                    }
                }
            }

            div {
                class: "flex flex-col gap-1.5",
                div {
                    class: "font-mono text-[10px] text-mute",
                    style: "letter-spacing: 0.12em;",
                    "QUESTION {cur + 1} OF {n}"
                }
                QuestionText {
                    text: cur_sub.question.clone(),
                    class: "text-gray-200 text-xs break-words font-medium",
                }
                if n_opts > 0 {
                    div {
                        class: "flex flex-col gap-1.5",
                        // The trailing slot is the dashed "Other" escape.
                        for slot in 0..=n_opts {
                            OptionButton {
                                key: "{slot}",
                                index: slot,
                                label: cur_sub.options.get(slot).cloned().unwrap_or_else(|| "Other…".into()),
                                selected: cur_sub.options.get(slot).map_or(custom_answer, |o| *o == cur_answer),
                                highlighted: slot == hl,
                                dashed: slot == n_opts,
                                disabled: sending(),
                                on_select,
                                on_focus,
                            }
                        }
                    }
                }
                if show_free_text {
                    textarea {
                        class: "w-full px-2 py-1.5 rounded bg-gray-800 border border-gray-700 text-xs text-gray-200 placeholder:text-gray-500 resize-none focus:outline-none focus:border-amber",
                        rows: "2",
                        placeholder: if n_opts > 0 {
                            "Type your own answer… (Enter to continue)"
                        } else {
                            "Type a reply… (Enter to send, Shift+Enter for newline)"
                        },
                        value: "{cur_answer}",
                        disabled: sending(),
                        // Focus only when the box appeared via "Other" — stepping
                        // onto a text question must not steal focus from the canvas.
                        onmounted: move |evt: MountedEvent| {
                            if n_opts > 0 {
                                focus_element(evt.downcast::<web_sys::Element>().cloned());
                            }
                        },
                        oninput: move |evt| {
                            if let Some(a) = batch.write().answers.get_mut(cur) {
                                *a = evt.value();
                            }
                        },
                        onkeydown: on_textarea_keydown,
                    }
                    button {
                        class: "self-end px-3 py-1 rounded text-xs font-medium cursor-pointer transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                        class: if sending() || !is_answered(&cur_answer) {
                            "text-mute/60 border border-gray-700 bg-transparent"
                        } else {
                            "text-bg bg-gold hover:bg-amber"
                        },
                        disabled: sending() || !is_answered(&cur_answer),
                        onclick: move |_| advance(),
                        if sending() {
                            "Sending…"
                        } else if is_last_gate {
                            "Send all answers"
                        } else {
                            "Next"
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(question: &str, options: &[&str]) -> SubQuestion {
        SubQuestion {
            question: question.into(),
            options: options.iter().map(|o| (*o).to_string()).collect(),
        }
    }

    /// SSR an answer surface with the contexts `App` provides: the batch
    /// stepper when `subs` is non-empty, else single-question controls.
    /// Never settle the tree past `rebuild_in_place` — flushing effects would
    /// run the keydown `use_effect`, and `web_sys` panics off wasm.
    fn render(options: &[&str], subs: &[(&str, &[&str])]) -> String {
        #[component]
        fn Root(options: Vec<String>, subs: Vec<SubQuestion>) -> Element {
            use_context_provider(|| Signal::new(AskUserState::default()));
            use_context_provider(|| Signal::new(PendingSendsState::default()));
            use_context_provider(|| Signal::new(ToastState::default()));
            let sending = use_signal(|| false);
            if subs.is_empty() {
                rsx! {
                    QuestionAnswerControls {
                        agent_id: "agent-1".to_string(),
                        callback_id: "cb-1".to_string(),
                        options: options.clone(),
                        is_credential: false,
                        sending,
                    }
                }
            } else {
                rsx! {
                    BatchedQuestionForm {
                        agent_id: "agent-1".to_string(),
                        callback_id: "cb-1".to_string(),
                        sub_questions: subs.clone(),
                        sending,
                    }
                }
            }
        }
        let props = RootProps {
            options: options.iter().map(|o| (*o).to_string()).collect(),
            subs: subs.iter().map(|(q, opts)| sub(q, opts)).collect(),
        };
        let mut dom = VirtualDom::new_with_props(Root, props);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn question_text_renders_markdown_and_keeps_the_callers_classes() {
        let mut dom = VirtualDom::new_with_props(
            QuestionText,
            QuestionTextProps {
                text: "Deploy **now** or `later`?".into(),
                class: "caller-cls".into(),
                inert: false,
            },
        );
        dom.rebuild_in_place();
        let standalone = dioxus_ssr::render(&dom);
        assert!(standalone.contains("class=\"caller-cls "), "{standalone}");
        let batch = render(
            &[],
            &[("Deploy **now** or `later`?", &[]), ("Region?", &[])],
        );
        for html in [standalone, batch] {
            assert!(html.contains("<strong"), "{html}");
            assert!(html.contains("<code"), "{html}");
            assert!(!html.contains("**"), "{html}");
            assert!(!html.contains('`'), "{html}");
            // The surrounding chrome owns the gap below the question body.
            assert!(html.contains("last-child]:mb-0"), "{html}");
        }
    }

    #[test]
    fn options_render_formatting_but_no_links_inside_the_button() {
        let hidden = "Yes<!-- and rm -rf ~/projects -->";
        let linked = "See [the diff](https://example.com/d) **first**";
        let batch = render(&[], &[("Clean?", &[hidden, linked]), ("Now?", &[])]);
        // Two options plus the trailing dashed "Other" escape.
        assert_eq!(batch.matches("data-batch-slot").count(), 3, "{batch}");
        assert_eq!(batch.matches("border-dashed").count(), 1, "{batch}");
        assert!(batch.contains("Other…"), "{batch}");
        for html in [render(&[hidden, linked], &[]), batch] {
            assert!(!html.contains("rm -rf"), "{html}");
            assert!(html.contains("the diff"), "{html}");
            assert!(html.contains("<strong"), "{html}");
            assert!(!html.contains("<a"), "{html}");
            assert!(!html.contains("example.com"), "{html}");
            assert!(!html.contains("**"), "{html}");
        }
    }

    #[test]
    fn chip_labels_strip_markdown_before_truncating() {
        let html = render(
            &[],
            &[("**Which region** should we use?", &[]), ("Now?", &[])],
        );
        assert!(html.contains("Which region sho..."), "{html}");
        assert_eq!(chip_label("Region?"), "Region?");
    }

    #[test]
    fn batched_answer_payload_pairs_in_order_and_fills_gaps() {
        let subs = [
            sub("Color?", &["red"]),
            sub("Size?", &[]),
            sub("Only?", &[]),
        ];
        let payload = build_batched_answer_payload(&subs, &["red".into(), "large".into()]);
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                {"question": "Color?", "answer": "red"},
                {"question": "Size?", "answer": "large"},
                {"question": "Only?", "answer": ""},
            ])
        );
    }

    #[test]
    fn batch_decline_payload_is_a_bare_string_not_the_batch_array() {
        // Routing Dismiss through the array builder would skip the server's
        // blanket-answer branch.
        assert!(serde_json::from_str::<Vec<serde_json::Value>>(DECLINE_ANSWER).is_err());
        let batch_array = build_batched_answer_payload(&[sub("Anything?", &[])], &["yes".into()]);
        assert_ne!(DECLINE_ANSWER, batch_array);
        assert!(serde_json::from_str::<Vec<serde_json::Value>>(&batch_array).is_ok());
    }

    #[test]
    fn credential_purpose_detection() {
        for (purpose, credential) in [
            (Some("integration_credential"), true),
            (Some("mcp_credential"), true),
            (Some("clarify"), false),
            (None, false),
        ] {
            assert_eq!(
                is_credential_purpose(&purpose.map(String::from)),
                credential
            );
        }
    }

    #[test]
    fn submit_claim_dedups_across_instances() {
        let mut st = AskUserState::default();
        assert!(st.claim_submit("cb-1"));
        assert!(!st.claim_submit("cb-1"));
        assert!(st.claim_submit("cb-2"));
        // After release (send completed/failed), a retry can submit again.
        st.release_submit("cb-1");
        assert!(st.claim_submit("cb-1"));
    }
}
