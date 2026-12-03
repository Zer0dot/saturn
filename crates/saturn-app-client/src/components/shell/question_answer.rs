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

/// Per-chip "answered" state: checked once its sub-question holds a
/// non-empty (trimmed) answer.
pub(crate) fn chip_checked(answers: &[String]) -> Vec<bool> {
    answers.iter().map(|a| !a.trim().is_empty()).collect()
}

/// Every sub-question has a non-empty answer — the gate for submitting the batch.
pub(crate) fn all_answered(answers: &[String]) -> bool {
    !answers.is_empty() && answers.iter().all(|a| !a.trim().is_empty())
}

/// Outcome of answering the question at `current`. `all_done` means the whole
/// batch is answered and the caller should submit; otherwise advance to `next`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StepAdvance {
    /// Index to show next; equals `current` when nothing is left unanswered.
    pub next: usize,
    /// True once every sub-question has a non-empty answer.
    pub all_done: bool,
}

/// Pick the next unanswered question, scanning forward from `current` with
/// wrap-around to the nearest still-open one. Signals completion when none remain.
pub(crate) fn advance_after_answer(answers: &[String], current: usize) -> StepAdvance {
    if all_answered(answers) {
        return StepAdvance {
            next: current,
            all_done: true,
        };
    }
    let n = answers.len();
    let next = (1..=n)
        .map(|off| (current + off) % n)
        .find(|&i| answers[i].trim().is_empty())
        .unwrap_or(current);
    StepAdvance {
        next,
        all_done: false,
    }
}

/// Previous question for Left-arrow nav. Free movement regardless of answered
/// state, clamped at the first question (no wrap).
pub(crate) fn nav_prev(current: usize) -> usize {
    current.saturating_sub(1)
}

/// Next question for Right-arrow nav. Free movement regardless of answered
/// state, clamped at the last question (no wrap).
pub(crate) fn nav_next(len: usize, current: usize) -> usize {
    let last = len.saturating_sub(1);
    (current + 1).min(last)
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

/// What a keydown should do to the batch stepper. Only Left/Right navigate,
/// and only outside an editable field (where arrows move the caret instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrowNav {
    Prev,
    Next,
    Ignore,
}

/// Editable focus always yields `Ignore` so the caret moves; otherwise
/// Left/Right map to `Prev`/`Next`.
pub(crate) fn arrow_nav_decision(key: &str, editable: bool) -> ArrowNav {
    if editable {
        return ArrowNav::Ignore;
    }
    match key {
        "ArrowLeft" => ArrowNav::Prev,
        "ArrowRight" => ArrowNav::Next,
        _ => ArrowNav::Ignore,
    }
}

/// What a keydown should do to the option list of the CURRENT batch question.
/// Complements `arrow_nav_decision` (Left/Right question nav): Up/Down move the
/// highlight and Enter selects, only for option questions outside an editable field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionKeyAction {
    MovePrev,
    MoveNext,
    Select,
    Ignore,
}

/// Decide what a keydown does to the highlighted option. `Ignore` while typing,
/// on a text question, or with no options. Up/Down map to `MovePrev`/`MoveNext`,
/// clamped (no wrap) at the ends; Enter is always `Select`.
pub(crate) fn option_key_decision(
    key: &str,
    n_options: usize,
    highlighted: usize,
    editable: bool,
    is_option_question: bool,
) -> OptionKeyAction {
    if editable || !is_option_question || n_options == 0 {
        return OptionKeyAction::Ignore;
    }
    match key {
        "ArrowUp" => {
            if highlighted == 0 {
                OptionKeyAction::Ignore
            } else {
                OptionKeyAction::MovePrev
            }
        }
        "ArrowDown" => {
            if highlighted + 1 >= n_options {
                OptionKeyAction::Ignore
            } else {
                OptionKeyAction::MoveNext
            }
        }
        "Enter" => OptionKeyAction::Select,
        _ => OptionKeyAction::Ignore,
    }
}

/// Keyboard/mouse slots for an option question: each option plus the trailing
/// "Other" free-text slot. Zero for text questions (nothing to highlight).
pub(crate) fn option_slot_count(n_options: usize) -> usize {
    if n_options == 0 {
        0
    } else {
        n_options + 1
    }
}

/// An answer typed via "Other": non-empty and, trimmed, not one of the options.
pub(crate) fn is_other_answer(answer: &str, options: &[String]) -> bool {
    let t = answer.trim();
    !t.is_empty() && !options.iter().any(|o| o.trim() == t)
}

/// Where the highlight lands when a question becomes visible: its selected
/// option, the "Other" slot for a custom answer, else the first option.
pub(crate) fn default_highlight(options: &[String], answer: &str) -> usize {
    if let Some(i) = options.iter().position(|o| o.trim() == answer.trim()) {
        return i;
    }
    if is_other_answer(answer, options) {
        options.len()
    } else {
        0
    }
}

/// Whether activating the "Other" slot advances instead of opening the box:
/// keyboard Enter on an already-custom answer gets real-option Enter parity;
/// a mouse click always opens the box to edit.
pub(crate) fn other_slot_advances(via_keyboard: bool, answer_is_custom: bool) -> bool {
    via_keyboard && answer_is_custom
}

/// Whether the free-text answer box is visible: always for text questions,
/// else only once "Other" was opened or the answer is already custom.
pub(crate) fn free_text_visible(
    n_options: usize,
    other_open: bool,
    answer_is_custom: bool,
) -> bool {
    n_options == 0 || other_open || answer_is_custom
}

/// Clamp a highlight to the live question's slots. The index outlives a
/// question switch, so a stale "Other" slot must never select here.
pub(crate) fn clamp_highlight(highlighted: usize, slots: usize) -> usize {
    highlighted.min(slots.saturating_sub(1))
}

/// Where real DOM focus belongs for the visible question: the keyboard
/// highlight IS the browser's focus, never a painted ring on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusTarget {
    FreeText,
    Slot(usize),
    None,
}

/// The free-text box when it is showing and the highlight sits off the real
/// options, else the highlighted option button; nothing without either.
pub(crate) fn focus_target(
    n_options: usize,
    highlighted: usize,
    free_text_shown: bool,
) -> FocusTarget {
    if free_text_shown && highlighted >= n_options {
        FocusTarget::FreeText
    } else if n_options > 0 {
        FocusTarget::Slot(clamp_highlight(highlighted, option_slot_count(n_options)))
    } else {
        FocusTarget::None
    }
}

/// Whether this instance's window keydown listener should act.
pub(crate) fn stepper_keys_enabled(surface_visible: bool, owns_focus: bool) -> bool {
    surface_visible && owns_focus
}

/// Which batched stepper a keydown belongs to: the one holding focus, or — with
/// focus resting on `<body>` — the only one on screen. Several mount at once (a
/// panel card per batched ask, plus the composer takeover) holding separate
/// answers, so two must never answer one keypress together. The lone-stepper
/// branch is only sound alongside this instance's own visibility gate.
pub(crate) fn stepper_owns_focus(
    focus_at_body: bool,
    focus_inside_root: bool,
    visible_steppers: usize,
) -> bool {
    if focus_at_body {
        visible_steppers == 1
    } else {
        focus_inside_root
    }
}

/// Whether to suppress a key's default action. A form holding focus suppresses
/// even off screen: its focused option button still activates natively.
pub(crate) fn suppress_default(
    owns_key: bool,
    focus_inside_root: bool,
    keys_enabled: bool,
) -> bool {
    owns_key && (focus_inside_root || keys_enabled)
}

/// On-screen test for a surface: area, and overlap with the viewport. A closed
/// popover and the agent drawer parked at `translateX(100%)` stay mounted.
pub(crate) fn rect_on_screen(
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    viewport_w: f64,
    viewport_h: f64,
) -> bool {
    right > left
        && bottom > top
        && right > 0.0
        && bottom > 0.0
        && left < viewport_w
        && top < viewport_h
}

/// Keys the stepper consumes. Editable focus yields to the caret; Enter yields
/// to any focused control that is not an option slot (chip, Next, Dismiss).
pub(crate) fn stepper_owns_key(
    key: &str,
    editable: bool,
    is_option_question: bool,
    enter_targets_slot: bool,
) -> bool {
    if editable {
        return false;
    }
    match key {
        "ArrowLeft" | "ArrowRight" => true,
        "ArrowUp" | "ArrowDown" => is_option_question,
        "Enter" => is_option_question && enter_targets_slot,
        _ => false,
    }
}

/// A keydown's two independent effects. Auto-repeat still suppresses the
/// default while never acting: applying `prevent` only when `act` holds would
/// let a held Enter insert newlines and natively re-click the focused option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyOutcome {
    pub prevent: bool,
    pub act: bool,
}

/// Whether a keydown originated in a text field, judged on the event TARGET:
/// focus can move mid-dispatch when a committing textarea unmounts, so the
/// active element (the fallback for element-less events) must never win.
pub(crate) fn editable_key_origin(target_tag: Option<&str>, focus_tag: Option<&str>) -> bool {
    target_tag
        .or(focus_tag)
        .is_some_and(|t| t.eq_ignore_ascii_case("input") || t.eq_ignore_ascii_case("textarea"))
}

/// Window-listener decision: the stepper prevents every key it owns, and acts
/// on all but auto-repeat. A claimed key (default already prevented by an
/// earlier handler) is dead here: re-renders run between listeners, so the
/// press that committed an answer must not replay against the next question.
pub(crate) fn stepper_key_outcome(
    key: &str,
    editable: bool,
    is_option_question: bool,
    enter_targets_slot: bool,
    is_repeat: bool,
    claimed: bool,
) -> KeyOutcome {
    if claimed {
        return KeyOutcome {
            prevent: false,
            act: false,
        };
    }
    let owns = stepper_owns_key(key, editable, is_option_question, enter_targets_slot);
    KeyOutcome {
        prevent: owns,
        act: owns && !is_repeat,
    }
}

/// Answer-box Enter decision. Shift keeps the newline; auto-repeat, an empty
/// answer and an in-flight send suppress it without committing.
pub(crate) fn enter_outcome(
    shift: bool,
    is_repeat: bool,
    empty: bool,
    sending: bool,
) -> KeyOutcome {
    KeyOutcome {
        prevent: !shift,
        act: !shift && !is_repeat && !empty && !sending,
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

/// Whether the current user may answer this ask. A `None` target means anyone
/// can answer; otherwise only the explicitly targeted user.
pub(crate) fn can_answer_question(target_user: &Option<String>, my_id: Option<&str>) -> bool {
    match target_user {
        None => true,
        Some(tid) => my_id == Some(tid.as_str()),
    }
}

/// The focused element, or None when focus rests nowhere.
fn active_element() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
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
                                if let Some(el) = evt.downcast::<web_sys::Element>() {
                                    if let Ok(el) = el.clone().dyn_into::<web_sys::HtmlElement>() {
                                        let _ = el.focus();
                                    }
                                }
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_batched_answer(
    mut ask_user: Signal<AskUserState>,
    pending_sends: Signal<PendingSendsState>,
    toasts: Signal<ToastState>,
    mut sending: Signal<bool>,
    agent_id: String,
    callback_id: String,
    subs: Vec<SubQuestion>,
    answers: Vec<String>,
) {
    if sending() {
        return;
    }
    // Cross-instance dedup (see `submit_user_answer`): both mounted instances
    // have their own keydown listener, so one Enter could fire two submits.
    if !ask_user.write().claim_submit(&callback_id) {
        return;
    }
    sending.set(true);
    let payload = build_batched_answer_payload(&subs, &answers);
    // Summary bubble, not raw JSON; the finalized row is a framed Q/A block,
    // so the drain's unmatched-row fallback releases it, not text equality.
    let bubble = format!("Answered {} questions", subs.len());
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
    // Selected wins (filled gold); else the keyboard highlight gets a solid
    // amber border. The dashed variant marks the free-text "Other" escape.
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

    let n = sub_questions.len();
    // Answer slots + visible-question index; both reset on callback change —
    // the form is a reused singleton, so stale answers/index would bleed in.
    let mut answers = use_signal(|| vec![String::new(); n]);
    let mut current = use_signal(|| 0usize);
    // Per-question "Other" expansion for option questions.
    let mut other_open = use_signal(|| vec![false; n]);
    // Keyboard highlight + the question index it belongs to (re-seeds when
    // navigation changes the visible question).
    let mut highlighted_option = use_signal(|| 0usize);
    let mut hl_question = use_signal(|| usize::MAX);
    // Batch identity mirrored into signals so the once-registered window keydown
    // listener acts on the LIVE batch after a component-reuse prop swap — Enter
    // on the final option must submit the current callback, not a stale one.
    let mut subs_sig = use_signal(|| sub_questions.clone());
    let mut agent_sig = use_signal(|| agent_id.clone());
    let mut cb_sig = use_signal(|| callback_id.clone());
    // Root element, captured once on mount; the window keydown listener reads it
    // to gate on visibility and on focus ownership.
    let mut root_el = use_signal(|| None::<web_sys::Element>);
    // Set by every user-initiated step; never on mount, so an appearing
    // surface cannot steal focus.
    let mut focus_pending = use_signal(|| false);
    let mut current_cb = use_signal(String::new);
    if *current_cb.read() != callback_id {
        current_cb.set(callback_id.clone());
        answers.set(vec![String::new(); n]);
        current.set(0);
        other_open.set(vec![false; n]);
        highlighted_option.set(0);
        hl_question.set(usize::MAX);
        subs_sig.set(sub_questions.clone());
        agent_sig.set(agent_id.clone());
        cb_sig.set(callback_id.clone());
        focus_pending.set(false);
        sending.set(false);
    }

    // Read signals into vars before rsx! so reactivity tracks cleanly.
    let answers_vec = answers.read().clone();
    let checks = chip_checked(&answers_vec);
    let cur = current().min(n.saturating_sub(1));
    // Call sites gate on len > 1; render nothing rather than panic if that changes.
    let Some(cur_sub) = sub_questions.get(cur) else {
        return rsx! {};
    };
    let cur_answer = answers_vec.get(cur).cloned().unwrap_or_default();
    // Re-seed the highlight when the visible question changes: land on the
    // already-selected option (or "Other" for a custom answer), else the first.
    let default_hl = default_highlight(&cur_sub.options, &cur_answer);
    if *hl_question.read() != cur {
        hl_question.set(cur);
        highlighted_option.set(default_hl);
    }
    let n_opts = cur_sub.options.len();
    let slots = option_slot_count(n_opts);
    // Read into a var (subscribes this render) and clamp defensively.
    let hl = clamp_highlight(highlighted_option(), slots);
    let custom_answer = is_other_answer(&cur_answer, &cur_sub.options);
    let other_flag = other_open.read().get(cur).copied().unwrap_or(false);
    let show_free_text = free_text_visible(n_opts, other_flag, custom_answer);
    // No other gaps left → answering the current question submits, not advances.
    let others_open = answers_vec
        .iter()
        .enumerate()
        .filter(|(i, a)| *i != cur && a.trim().is_empty())
        .count();
    let is_last_gate = others_open == 0;

    // Commit-then-advance: submit the batch or step to the next open question.
    // Uses `try_*` reads so the long-lived window keydown listener can act on
    // the live batch even mid-unmount, where dropped storage returns early.
    let mut do_advance = move || {
        if sending.try_read().map(|s| *s).unwrap_or(true) {
            return;
        }
        let Ok(a) = answers.try_read().map(|a| a.clone()) else {
            return;
        };
        let Ok(c) = current.try_read().map(|c| *c) else {
            return;
        };
        let step = advance_after_answer(&a, c);
        if step.all_done {
            let (Ok(subs), Ok(aid), Ok(cid)) = (
                subs_sig.try_read().map(|s| s.clone()),
                agent_sig.try_read().map(|s| s.clone()),
                cb_sig.try_read().map(|s| s.clone()),
            ) else {
                return;
            };
            submit_batched_answer(ask_user, pending_sends, toasts, sending, aid, cid, subs, a);
        } else {
            if let Ok(mut cur) = current.try_write() {
                *cur = step.next;
            }
            if let Ok(mut f) = focus_pending.try_write() {
                *f = true;
            }
        }
    };

    // Commit option `opt_index` into `answers`, then advance. Single select path
    // shared by button onclick and keyboard Enter; `try_*` so it is safe from
    // the window listener too.
    let select_option = move |opt_index: usize, via_keyboard: bool| {
        if sending.try_read().map(|s| *s).unwrap_or(true) {
            return;
        }
        let Ok(c) = current.try_read().map(|c| *c) else {
            return;
        };
        let n = match subs_sig.try_read() {
            Ok(s) => s.get(c).map(|q| q.options.len()).unwrap_or(0),
            Err(_) => return,
        };
        // The trailing "Other" slot: keyboard Enter on a committed custom
        // answer advances (option parity); otherwise open the free-text box.
        if n > 0 && opt_index >= n {
            let custom = match (answers.try_read(), subs_sig.try_read()) {
                (Ok(a), Ok(s)) => a
                    .get(c)
                    .zip(s.get(c))
                    .map(|(ans, q)| is_other_answer(ans, &q.options))
                    .unwrap_or(false),
                _ => false,
            };
            if other_slot_advances(via_keyboard, custom) {
                do_advance();
                return;
            }
            if let Ok(mut o) = other_open.try_write() {
                if c < o.len() {
                    o[c] = true;
                }
            }
            // A reused box skips `onmounted`, so focus it from the effect.
            if let Ok(mut f) = focus_pending.try_write() {
                *f = true;
            }
            return;
        }
        let opt = match subs_sig.try_read() {
            Ok(s) => s.get(c).and_then(|q| q.options.get(opt_index)).cloned(),
            Err(_) => return,
        };
        let Some(opt) = opt else {
            return;
        };
        // A picked option supersedes and collapses any "Other" draft.
        if let Ok(mut o) = other_open.try_write() {
            if c < o.len() {
                o[c] = false;
            }
        }
        if let Ok(mut a) = answers.try_write() {
            if c < a.len() {
                a[c] = opt;
            }
        }
        do_advance();
    };

    // Window-level keydown (not onkeydown) so it fires even after focus leaves
    // the subtree. Uses try_read/try_write on component-local signals: on
    // unmount the storage drops while a queued browser callback can still fire.
    let listener: Rc<RefCell<Vec<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(Vec::new())));
    {
        let listener = listener.clone();
        use_effect(move || {
            // Register once per component lifetime — no stacked global listeners.
            if !listener.borrow().is_empty() {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            let target: web_sys::EventTarget = window.into();
            let mut sel = select_option;
            let handle = add_listener(&target, "keydown", move |evt| {
                let Ok(kev) = evt.dyn_into::<web_sys::KeyboardEvent>() else {
                    return;
                };
                let key = kev.key();
                let focus = active_element();
                let target_tag = kev
                    .target()
                    .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    .map(|el| el.tag_name());
                let focus_tag = focus.as_ref().map(|el| el.tag_name());
                let editable = editable_key_origin(target_tag.as_deref(), focus_tag.as_deref());
                let Ok(c) = current.try_read().map(|c| *c) else {
                    return;
                };
                // Slot count includes the trailing "Other" free-text slot.
                let (is_option, slots) = match subs_sig.try_read() {
                    Ok(s) => s
                        .get(c)
                        .map(|q| (!q.options.is_empty(), option_slot_count(q.options.len())))
                        .unwrap_or((false, 0)),
                    Err(_) => return,
                };
                let focus_at_body = focus.as_ref().map(is_body).unwrap_or(true);
                // Enter belongs to a focused chip/Next/Dismiss, not the stepper.
                let enter_targets_slot = focus_at_body
                    || focus
                        .as_ref()
                        .is_some_and(|el| matches!(el.closest("[data-batch-slot]"), Ok(Some(_))));
                // Decided before measuring anything: most keydowns in the app
                // are not ours, and the gates below cost layout.
                let outcome = stepper_key_outcome(
                    &key,
                    editable,
                    is_option,
                    enter_targets_slot,
                    kev.repeat(),
                    kev.default_prevented(),
                );
                if !outcome.prevent {
                    return;
                }
                let Ok(Some(root)) = root_el.try_read().map(|g| (*g).clone()) else {
                    return;
                };
                let focus_inside = focus.as_ref().is_some_and(|el| root.contains(Some(el)));
                let owns_focus =
                    stepper_owns_focus(focus_at_body, focus_inside, visible_stepper_count());
                let enabled = stepper_keys_enabled(surface_on_screen(&root), owns_focus);
                if suppress_default(outcome.prevent, focus_inside, enabled) {
                    kev.prevent_default();
                }
                if !enabled || !outcome.act {
                    return;
                }

                // Left/Right: free question navigation.
                let nav = arrow_nav_decision(&key, editable);
                if nav != ArrowNav::Ignore {
                    let Ok(a) = answers.try_read().map(|a| a.clone()) else {
                        return;
                    };
                    let next = match nav {
                        ArrowNav::Prev => nav_prev(c),
                        ArrowNav::Next => nav_next(a.len(), c),
                        ArrowNav::Ignore => return,
                    };
                    if let Ok(mut cur) = current.try_write() {
                        *cur = next;
                    }
                    if let Ok(mut f) = focus_pending.try_write() {
                        *f = true;
                    }
                    return;
                }

                // Up/Down/Enter on the CURRENT option question, resolved from
                // live signals (not registration-time state).
                let hl = clamp_highlight(
                    highlighted_option.try_read().map(|h| *h).unwrap_or(0),
                    slots,
                );
                match option_key_decision(&key, slots, hl, editable, is_option) {
                    OptionKeyAction::MovePrev => {
                        if let Ok(mut h) = highlighted_option.try_write() {
                            *h = h.saturating_sub(1);
                        }
                        if let Ok(mut f) = focus_pending.try_write() {
                            *f = true;
                        }
                    }
                    OptionKeyAction::MoveNext => {
                        if let Ok(mut h) = highlighted_option.try_write() {
                            *h = (*h + 1).min(slots.saturating_sub(1));
                        }
                        if let Ok(mut f) = focus_pending.try_write() {
                            *f = true;
                        }
                    }
                    OptionKeyAction::Select => sel(hl, true),
                    OptionKeyAction::Ignore => {}
                }
            });
            listener.borrow_mut().push(handle);
        });
    }
    use_drop(move || {
        listener.borrow_mut().clear();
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
        let c = current();
        let Some(q) = subs_sig.read().get(c).cloned() else {
            return;
        };
        let answer = answers.read().get(c).cloned().unwrap_or_default();
        let free_shown = free_text_visible(
            q.options.len(),
            other_open.read().get(c).copied().unwrap_or(false),
            is_other_answer(&answer, &q.options),
        );
        let selector = match focus_target(q.options.len(), highlighted_option(), free_shown) {
            FocusTarget::FreeText => "textarea".to_string(),
            FocusTarget::Slot(i) => format!("[data-batch-slot=\"{i}\"]"),
            FocusTarget::None => return,
        };
        if let Ok(Some(el)) = root.query_selector(&selector) {
            if let Ok(el) = el.dyn_into::<web_sys::HtmlElement>() {
                let _ = el.focus();
            }
        }
    });

    // Enter commits + advances (same path and guards as the Next/Send button);
    // Shift+Enter falls through to a newline.
    let on_textarea_keydown = {
        let mut adv = do_advance;
        move |evt: KeyboardEvent| {
            if evt.key() != Key::Enter {
                return;
            }
            let empty = answers
                .read()
                .get(cur)
                .map(|a| a.trim().is_empty())
                .unwrap_or(true);
            let outcome = enter_outcome(
                evt.modifiers().shift(),
                evt.is_auto_repeating(),
                empty,
                sending(),
            );
            if outcome.prevent {
                evt.prevent_default();
            }
            if !outcome.act {
                return;
            }
            adv();
        }
    };

    rsx! {
        div {
            class: "flex flex-col gap-3",
            // Capture the root so the window listener can gate on visibility.
            // Marks this instance for the visible-stepper count that decides
            // which form a keypress belongs to while focus rests on <body>.
            "data-stepper-root": "1",
            onmounted: move |evt: MountedEvent| {
                root_el.set(evt.downcast::<web_sys::Element>().cloned());
            },

            // Progress chips. Key sits directly on the looped button (not a
            // wrapper block) so Dioxus reconciles by key, not positionally.
            div {
                class: "flex flex-wrap gap-1.5 mb-2",
                for (idx, sub) in sub_questions.iter().enumerate() {
                    button {
                        key: "{idx}",
                        class: "flex items-center gap-1.5 px-2 py-0.5 rounded text-[10px] border transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed",
                        class: if checks.get(idx).copied().unwrap_or(false) {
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
                            current.set(idx);
                            focus_pending.set(true);
                        },
                        span {
                            class: "font-mono",
                            if checks.get(idx).copied().unwrap_or(false) {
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
                if !cur_sub.options.is_empty() {
                    div {
                        class: "flex flex-col gap-1.5",
                        for (opt_idx, option) in cur_sub.options.iter().enumerate() {
                            OptionButton {
                                key: "{opt_idx}",
                                index: opt_idx,
                                label: option.clone(),
                                selected: cur_answer == *option,
                                highlighted: opt_idx == hl,
                                dashed: false,
                                disabled: sending(),
                                on_select: move |idx| {
                                    // Sync the highlight so mouse + keyboard agree.
                                    highlighted_option.set(idx);
                                    let mut sel = select_option;
                                    sel(idx, false);
                                },
                                on_focus: move |idx| {
                                    let hl_now = *highlighted_option.read();
                                    if hl_now != idx {
                                        highlighted_option.set(idx);
                                    }
                                },
                            }
                        }
                        OptionButton {
                            index: n_opts,
                            label: "Other…".to_string(),
                            selected: custom_answer,
                            highlighted: hl == n_opts,
                            dashed: true,
                            disabled: sending(),
                            on_select: move |idx| {
                                highlighted_option.set(idx);
                                let mut sel = select_option;
                                sel(idx, false);
                            },
                            on_focus: move |idx| {
                                let hl_now = *highlighted_option.read();
                                if hl_now != idx {
                                    highlighted_option.set(idx);
                                }
                            },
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
                                if let Some(el) = evt.downcast::<web_sys::Element>() {
                                    if let Ok(el) = el.clone().dyn_into::<web_sys::HtmlElement>() {
                                        let _ = el.focus();
                                    }
                                }
                            }
                        },
                        oninput: move |evt| {
                            let mut a = answers.write();
                            if cur < a.len() {
                                a[cur] = evt.value();
                            }
                        },
                        onkeydown: on_textarea_keydown,
                    }
                    button {
                        class: "self-end px-3 py-1 rounded text-xs font-medium cursor-pointer transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                        class: if sending() || cur_answer.trim().is_empty() {
                            "text-mute/60 border border-gray-700 bg-transparent"
                        } else {
                            "text-bg bg-gold hover:bg-amber"
                        },
                        disabled: sending() || cur_answer.trim().is_empty(),
                        onclick: {
                            let mut adv = do_advance;
                            move |_| adv()
                        },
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

    fn answers(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn render_question_text(text: &str) -> String {
        let text = text.to_string();
        let mut dom = VirtualDom::new_with_props(
            QuestionText,
            QuestionTextProps {
                text,
                class: "text-xs".into(),
                inert: false,
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    /// SSR the batch stepper the way an ask surface mounts it: the contexts it
    /// reads come from `App`, so the test root has to provide them.
    /// Never settle the tree past `rebuild_in_place` — flushing effects would
    /// run the keydown `use_effect`, and `web_sys` panics off wasm.
    fn render_batch(subs: &[(&str, &[&str])]) -> String {
        #[component]
        fn Root(subs: Vec<SubQuestion>) -> Element {
            use_context_provider(|| Signal::new(AskUserState::default()));
            use_context_provider(|| Signal::new(PendingSendsState::default()));
            use_context_provider(|| Signal::new(ToastState::default()));
            let sending = use_signal(|| false);
            rsx! {
                BatchedQuestionForm {
                    agent_id: "agent-1".to_string(),
                    callback_id: "cb-1".to_string(),
                    sub_questions: subs.clone(),
                    sending,
                }
            }
        }

        let subs = subs
            .iter()
            .map(|(q, opts)| SubQuestion {
                question: (*q).to_string(),
                options: opts.iter().map(|o| (*o).to_string()).collect(),
            })
            .collect();
        let mut dom = VirtualDom::new_with_props(Root, RootProps { subs });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn batch_stepper_renders_the_question_as_markdown() {
        let html = render_batch(&[("Deploy **now** or `later`?", &[]), ("Region?", &[])]);
        assert!(html.contains("<strong"), "{html}");
        assert!(html.contains("<code"), "{html}");
        assert!(!html.contains("**"), "{html}");
        assert!(!html.contains('`'), "{html}");
    }

    fn render_controls(options: &[&str]) -> String {
        #[component]
        fn Root(options: Vec<String>) -> Element {
            use_context_provider(|| Signal::new(AskUserState::default()));
            use_context_provider(|| Signal::new(PendingSendsState::default()));
            use_context_provider(|| Signal::new(ToastState::default()));
            let sending = use_signal(|| false);
            rsx! {
                QuestionAnswerControls {
                    agent_id: "agent-1".to_string(),
                    callback_id: "cb-1".to_string(),
                    options: options.clone(),
                    is_credential: false,
                    sending,
                }
            }
        }
        let options = options.iter().map(|o| (*o).to_string()).collect();
        let mut dom = VirtualDom::new_with_props(Root, RootProps { options });
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn options_render_formatting_but_no_links_inside_the_button() {
        let hidden = "Yes<!-- and rm -rf ~/projects -->";
        let linked = "See [the diff](https://example.com/d) **first**";
        for html in [
            render_controls(&[hidden, linked]),
            render_batch(&[("Clean?", &[hidden, linked]), ("Now?", &[])]),
        ] {
            assert!(!html.contains("rm -rf"), "{html}");
            assert!(html.contains("the diff"), "{html}");
            assert!(html.contains("<strong"), "{html}");
            assert!(!html.contains("<a"), "{html}");
            assert!(!html.contains("example.com"), "{html}");
            assert!(!html.contains("**"), "{html}");
        }
    }

    #[test]
    fn batch_chips_show_flattened_question_text() {
        let html = render_batch(&[("**Which region** should we use?", &[]), ("Now?", &[])]);
        assert!(html.contains("Which region sho..."), "{html}");
    }

    #[test]
    fn question_text_renders_markdown_elements() {
        let html = render_question_text("Deploy **now** or `later`?");
        assert!(html.contains("<strong"), "{html}");
        assert!(html.contains("<code"), "{html}");
        assert!(!html.contains("**"), "{html}");
    }

    #[test]
    fn question_text_keeps_the_callers_classes() {
        let html = render_question_text("plain");
        assert!(html.contains("text-xs"), "{html}");
        // The surrounding chrome owns the gap below the question body.
        assert!(html.contains("last-child]:mb-0"), "{html}");
    }

    #[test]
    fn chip_label_strips_markdown_before_truncating() {
        assert_eq!(
            chip_label("**Which region** should we use?"),
            "Which region sho..."
        );
    }

    #[test]
    fn chip_label_leaves_short_plain_questions_alone() {
        assert_eq!(chip_label("Region?"), "Region?");
    }

    #[test]
    fn chip_checked_flips_on_non_empty_answer() {
        let a = answers(&["yes", "", "  ", "no"]);
        // Whitespace-only counts as unanswered; only real text checks the chip.
        assert_eq!(chip_checked(&a), vec![true, false, false, true]);
    }

    #[test]
    fn all_answered_only_when_every_slot_filled() {
        assert!(!all_answered(&answers(&["a", ""])));
        assert!(!all_answered(&answers(&["a", "   "])));
        assert!(all_answered(&answers(&["a", "b"])));
        // An empty batch is never "answered" (guards a spurious submit).
        assert!(!all_answered(&[]));
    }

    #[test]
    fn advance_steps_to_next_open_question() {
        let a = answers(&["x", "", ""]);
        assert_eq!(
            advance_after_answer(&a, 0),
            StepAdvance {
                next: 1,
                all_done: false
            }
        );
    }

    #[test]
    fn advance_signals_done_only_after_last_answer() {
        let a = answers(&["x", "y", "z"]);
        assert_eq!(
            advance_after_answer(&a, 2),
            StepAdvance {
                next: 2,
                all_done: true
            }
        );
    }

    #[test]
    fn advance_wraps_back_to_an_earlier_gap() {
        let a = answers(&["", "y", "z"]);
        assert_eq!(
            advance_after_answer(&a, 2),
            StepAdvance {
                next: 0,
                all_done: false
            }
        );
    }

    #[test]
    fn enter_advances_mid_batch_but_submits_on_the_final_gap() {
        // Enter routes through `advance_after_answer` (same path as the button).
        let mid = answers(&["x", "", ""]);
        assert_eq!(
            advance_after_answer(&mid, 0),
            StepAdvance {
                next: 1,
                all_done: false
            }
        );
        let last = answers(&["x", "y", "z"]);
        assert!(advance_after_answer(&last, 2).all_done);
    }

    #[test]
    fn nav_prev_moves_one_left_regardless_of_answered_state() {
        // Free movement: Left steps to the adjacent index even when unanswered.
        assert_eq!(nav_prev(3), 2);
        assert_eq!(nav_prev(1), 0);
        // From the first question Left clamps — stay at 0, no wrap.
        assert_eq!(nav_prev(0), 0);
    }

    #[test]
    fn nav_next_moves_one_right_regardless_of_answered_state() {
        // Free movement: Right can land on an unanswered question.
        assert_eq!(nav_next(4, 0), 1);
        assert_eq!(nav_next(4, 2), 3);
        // From the last question Right clamps — stay at n-1, no wrap.
        assert_eq!(nav_next(4, 3), 3);
    }

    #[test]
    fn arrow_nav_navigates_outside_editable_fields() {
        assert_eq!(arrow_nav_decision("ArrowLeft", false), ArrowNav::Prev);
        assert_eq!(arrow_nav_decision("ArrowRight", false), ArrowNav::Next);
    }

    #[test]
    fn arrow_nav_ignored_while_typing_in_a_field() {
        // Editable focus → ignore so the caret moves instead of the question.
        assert_eq!(arrow_nav_decision("ArrowLeft", true), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("ArrowRight", true), ArrowNav::Ignore);
    }

    #[test]
    fn arrow_nav_ignores_non_horizontal_keys() {
        // Only Left/Right navigate; Up/Down and other keys are no-ops.
        assert_eq!(arrow_nav_decision("ArrowUp", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("ArrowDown", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("Enter", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("a", false), ArrowNav::Ignore);
    }

    #[test]
    fn option_keys_move_highlight_and_clamp_at_both_ends() {
        assert_eq!(
            option_key_decision("ArrowDown", 3, 0, false, true),
            OptionKeyAction::MoveNext
        );
        assert_eq!(
            option_key_decision("ArrowUp", 3, 2, false, true),
            OptionKeyAction::MovePrev
        );
        // Clamp: Down on the last option and Up on the first are no-ops (no wrap).
        assert_eq!(
            option_key_decision("ArrowDown", 3, 2, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("ArrowUp", 3, 0, false, true),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn option_enter_selects_the_highlighted_option() {
        assert_eq!(
            option_key_decision("Enter", 3, 1, false, true),
            OptionKeyAction::Select
        );
    }

    #[test]
    fn option_keys_ignored_while_typing_or_on_text_questions() {
        // Editable focus → the field/caret owns Up/Down/Enter.
        assert_eq!(
            option_key_decision("ArrowDown", 3, 0, true, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", 3, 0, true, true),
            OptionKeyAction::Ignore
        );
        // Text question (not an option question) → the textarea owns the keys.
        assert_eq!(
            option_key_decision("ArrowDown", 0, 0, false, false),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", 0, 0, false, false),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn option_keys_ignore_unhandled_keys_and_empty_option_lists() {
        // Left/Right stay with the question-nav path; other keys are no-ops.
        assert_eq!(
            option_key_decision("ArrowLeft", 3, 1, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("a", 3, 1, false, true),
            OptionKeyAction::Ignore
        );
        // Zero options can't be highlighted or selected even if flagged option-y.
        assert_eq!(
            option_key_decision("Enter", 0, 0, false, true),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn submit_gate_blocks_until_every_answer_present() {
        // Navigation is free, but any empty slot blocks the combined send.
        assert!(!all_answered(&answers(&["x", "", "z"])));
        assert!(!all_answered(&answers(&["", "y", "z"])));
        assert!(all_answered(&answers(&["x", "y", "z"])));
    }

    #[test]
    fn build_batched_answer_payload_pairs_in_order() {
        let subs = vec![
            SubQuestion {
                question: "Color?".into(),
                options: vec!["red".into()],
            },
            SubQuestion {
                question: "Size?".into(),
                options: vec![],
            },
        ];
        let payload = build_batched_answer_payload(&subs, &["red".into(), "large".into()]);
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed[0]["question"], "Color?");
        assert_eq!(parsed[0]["answer"], "red");
        assert_eq!(parsed[1]["question"], "Size?");
        assert_eq!(parsed[1]["answer"], "large");
    }

    #[test]
    fn build_batched_answer_payload_fills_missing_answers_with_empty() {
        let subs = vec![SubQuestion {
            question: "Only?".into(),
            options: vec![],
        }];
        // Fewer answers than sub-questions → missing slot serializes as "".
        let payload = build_batched_answer_payload(&subs, &[]);
        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed[0]["answer"], "");
    }

    #[test]
    fn batch_decline_payload_is_a_bare_string_not_the_batch_array() {
        // Dismiss-on-batch contract: the payload stays a plain string, not the
        // JSON array — routing it through the array builder would skip the
        // server's blanket-answer branch.
        assert!(
            serde_json::from_str::<Vec<serde_json::Value>>(DECLINE_ANSWER).is_err(),
            "decline payload must not parse as the batch array"
        );
        let subs = vec![SubQuestion {
            question: "Anything?".into(),
            options: vec![],
        }];
        let batch_array = build_batched_answer_payload(&subs, &["yes".into()]);
        assert_ne!(
            DECLINE_ANSWER, batch_array,
            "decline must not equal a batched answer payload"
        );
        assert!(
            serde_json::from_str::<Vec<serde_json::Value>>(&batch_array).is_ok(),
            "sanity: the batch builder still emits a JSON array"
        );
    }

    #[test]
    fn option_slot_count_appends_other_only_for_option_questions() {
        // Text questions have no highlightable slots; option questions gain
        // one trailing "Other" slot.
        assert_eq!(option_slot_count(0), 0);
        assert_eq!(option_slot_count(1), 2);
        assert_eq!(option_slot_count(3), 4);
    }

    #[test]
    fn is_other_answer_only_for_non_empty_off_menu_text() {
        let opts = vec!["red".to_string(), "blue".to_string()];
        assert!(!is_other_answer("", &opts));
        assert!(!is_other_answer("   ", &opts));
        assert!(!is_other_answer("red", &opts));
        // Comparison is trimmed: padded option text is not a custom answer.
        assert!(!is_other_answer(" red ", &opts));
        assert!(is_other_answer("chartreuse", &opts));
    }

    #[test]
    fn default_highlight_prefers_selection_then_other_then_first() {
        let opts = vec!["red".to_string(), "blue".to_string()];
        assert_eq!(default_highlight(&opts, "blue"), 1);
        // Trimmed match still lands on the option, not the Other slot.
        assert_eq!(default_highlight(&opts, " blue "), 1);
        // A custom answer re-seeds onto the trailing "Other" slot.
        assert_eq!(default_highlight(&opts, "chartreuse"), 2);
        assert_eq!(default_highlight(&opts, ""), 0);
    }

    #[test]
    fn other_slot_advances_only_on_keyboard_with_custom_answer() {
        // Keyboard+custom advances; keyboard without custom and mouse open/edit.
        assert!(other_slot_advances(true, true));
        assert!(!other_slot_advances(true, false));
        assert!(!other_slot_advances(false, true));
        assert!(!other_slot_advances(false, false));
    }

    #[test]
    fn option_keys_reach_and_clamp_at_the_other_slot() {
        let slots = option_slot_count(2);
        // Down reaches/clamps at "Other"; Enter opens its free-text box.
        assert_eq!(
            option_key_decision("ArrowDown", slots, 1, false, true),
            OptionKeyAction::MoveNext
        );
        assert_eq!(
            option_key_decision("ArrowDown", slots, 2, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", slots, 2, false, true),
            OptionKeyAction::Select
        );
    }

    #[test]
    fn free_text_box_gated_behind_other_on_option_questions() {
        // Text always shows; options require "Other" open or a saved custom answer.
        assert!(free_text_visible(0, false, false));
        assert!(!free_text_visible(3, false, false));
        assert!(free_text_visible(3, true, false));
        assert!(free_text_visible(3, false, true));
    }

    #[test]
    fn stepper_keys_gated_on_surface_visibility() {
        assert!(!stepper_keys_enabled(false, true));
        assert!(stepper_keys_enabled(true, true));
        assert!(!stepper_keys_enabled(true, false));
    }

    #[test]
    fn only_the_focused_stepper_answers_a_keypress() {
        // Focus inside one form picks it and rules out every sibling, so two
        // pending asks can't both commit a default from one Enter.
        assert!(stepper_owns_focus(false, true, 3));
        assert!(!stepper_owns_focus(false, false, 3));
    }

    #[test]
    fn body_focus_only_drives_a_lone_stepper() {
        // Focus falls to <body> whenever the focused node unmounts; a sole
        // on-screen form still takes keys, but siblings force a deliberate pick.
        assert!(stepper_owns_focus(true, false, 1));
        assert!(!stepper_owns_focus(true, false, 2));
        assert!(!stepper_owns_focus(true, false, 0));
        // The lone count is a sibling test, not a self test: an off-screen form
        // sees a count of 1 too, and its own visibility gate is what excludes it.
        assert!(!stepper_keys_enabled(
            false,
            stepper_owns_focus(true, false, 1)
        ));
    }

    #[test]
    fn a_focused_form_suppresses_defaults_even_off_screen() {
        // Parking the drawer doesn't blur: the focused option button would
        // still activate natively on Enter, walking the batch out of sight.
        assert!(suppress_default(true, true, false));
        assert!(suppress_default(true, false, true));
        assert!(!suppress_default(true, false, false));
        assert!(!suppress_default(false, true, true));
    }

    #[test]
    fn parked_surface_is_offscreen_despite_being_laid_out() {
        // The agent drawer stays mounted at translateX(100%): full size, fully
        // past the right edge; at 1040 it is on screen.
        assert!(!rect_on_screen(1440.0, 0.0, 1840.0, 900.0, 1440.0, 900.0));
        assert!(rect_on_screen(1040.0, 0.0, 1440.0, 900.0, 1440.0, 900.0));
        // Parked off the left edge, and pushed below the fold.
        assert!(!rect_on_screen(-400.0, 0.0, 0.0, 900.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 900.0, 300.0, 1200.0, 1440.0, 900.0));
        // Collapsed to nothing: display:none, zero height, zero width.
        assert!(!rect_on_screen(0.0, 0.0, 0.0, 0.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 40.0, 300.0, 40.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 40.0, 10.0, 300.0, 1440.0, 900.0));
        // Scrolled fully above the fold, and partly off the top.
        assert!(!rect_on_screen(10.0, -300.0, 300.0, 0.0, 1440.0, 900.0));
        assert!(rect_on_screen(10.0, -50.0, 300.0, 40.0, 1440.0, 900.0));
    }

    #[test]
    fn enter_yields_to_a_focused_control_that_is_not_an_option_slot() {
        // Tabbing to Dismiss/ANSWER LATER/Next/a chip must activate it, not
        // commit the highlighted option.
        assert!(!stepper_owns_key("Enter", false, true, false));
        assert!(stepper_owns_key("Enter", false, true, true));
        // Text questions never take Enter — the answer box owns it.
        assert!(!stepper_owns_key("Enter", false, false, true));
        // Arrows don't care which control holds focus; Enter does.
        assert!(stepper_owns_key("ArrowLeft", false, false, false));
        assert!(stepper_owns_key("ArrowRight", false, true, false));
        // Up/Down only move a highlight that exists.
        assert!(stepper_owns_key("ArrowUp", false, true, true));
        assert!(!stepper_owns_key("ArrowDown", false, false, true));
        // Typing owns every key.
        assert!(!stepper_owns_key("Enter", true, true, true));
        assert!(!stepper_owns_key("ArrowLeft", true, false, false));
        // Unhandled keys pass through to the page.
        assert!(!stepper_owns_key("a", false, true, true));
    }

    #[test]
    fn auto_repeat_is_prevented_but_never_acts() {
        // The ordering that keeps a held Enter from walking the batch: focus
        // sits on an option button, so failing to prevent re-clicks it natively.
        let held = stepper_key_outcome("Enter", false, true, true, true, false);
        assert_eq!(
            held,
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        let tapped = stepper_key_outcome("Enter", false, true, true, false, false);
        assert_eq!(
            tapped,
            KeyOutcome {
                prevent: true,
                act: true
            }
        );
        let foreign = stepper_key_outcome("a", false, true, true, false, false);
        assert_eq!(
            foreign,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
    }

    #[test]
    fn a_claimed_keydown_never_acts_again() {
        // Pins the replay bug: the Enter that committed an "Other" answer must
        // not re-enter via the window listener and auto-pick the next default.
        let replayed = stepper_key_outcome("Enter", false, true, true, false, true);
        assert_eq!(
            replayed,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
        // Claimed arrows are equally dead — no half-owned keys.
        let arrow = stepper_key_outcome("ArrowDown", false, true, true, false, true);
        assert_eq!(
            arrow,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
    }

    #[test]
    fn editable_is_judged_on_the_event_target_not_focus() {
        // Mid-dispatch the committing textarea unmounts and focus moves to a
        // slot button; the key still originated in the textarea.
        assert!(editable_key_origin(Some("TEXTAREA"), Some("BUTTON")));
        assert!(editable_key_origin(Some("INPUT"), None));
        // Focus in a field never editable-taints a key pressed elsewhere.
        assert!(!editable_key_origin(Some("BUTTON"), Some("TEXTAREA")));
        assert!(!editable_key_origin(Some("BODY"), Some("TEXTAREA")));
        // Element-less events (synthetic) fall back to the focused element.
        assert!(editable_key_origin(None, Some("textarea")));
        assert!(!editable_key_origin(None, Some("div")));
        assert!(!editable_key_origin(None, None));
    }

    #[test]
    fn answer_box_enter_commits_once_per_deliberate_press() {
        let act = |o: KeyOutcome| o.act;
        assert!(act(enter_outcome(false, false, false, false)));
        // Held Enter still suppresses the newline but must not commit again.
        assert_eq!(
            enter_outcome(false, true, false, false),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        // Shift keeps the newline; empty and in-flight sends suppress it.
        assert_eq!(
            enter_outcome(true, false, false, false),
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
        // Empty and in-flight still swallow the newline, they just don't send.
        assert_eq!(
            enter_outcome(false, false, true, false),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        assert_eq!(
            enter_outcome(false, false, false, true),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
    }

    #[test]
    fn clamp_highlight_pins_a_stale_slot_to_the_live_question() {
        // Highlight outlives a question switch: a 5-slot question's "Other"
        // index must not select past a 3-slot one.
        assert_eq!(clamp_highlight(4, 3), 2);
        assert_eq!(clamp_highlight(1, 3), 1);
        // No slots (text question) collapses to 0 rather than underflowing.
        assert_eq!(clamp_highlight(4, 0), 0);
    }

    #[test]
    fn focus_target_follows_the_highlight_across_slot_kinds() {
        assert_eq!(focus_target(3, 1, false), FocusTarget::Slot(1));
        // "Other" highlighted: the dashed button until its box opens.
        assert_eq!(focus_target(3, 3, false), FocusTarget::Slot(3));
        assert_eq!(focus_target(3, 3, true), FocusTarget::FreeText);
        // Box open but the highlight moved back onto a real option.
        assert_eq!(focus_target(3, 1, true), FocusTarget::Slot(1));
        assert_eq!(focus_target(0, 0, true), FocusTarget::FreeText);
        // A stale highlight clamps rather than missing every slot.
        assert_eq!(focus_target(2, 9, false), FocusTarget::Slot(2));
        assert_eq!(focus_target(0, 0, false), FocusTarget::None);
    }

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
    fn submit_claim_dedups_across_instances() {
        // Two instances submitting the SAME callback must collapse to one POST.
        let mut st = AskUserState::default();
        assert!(st.claim_submit("cb-1"));
        assert!(!st.claim_submit("cb-1"));
        assert!(st.claim_submit("cb-2"));
        // After release (send completed/failed), a retry can submit again.
        st.release_submit("cb-1");
        assert!(st.claim_submit("cb-1"));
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
