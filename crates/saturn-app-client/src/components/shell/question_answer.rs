//! Shared answer mechanics for a user-facing `ask_user` callback, used by both
//! the toolbar `QuestionsPanel` and the in-chat composer takeover. Each surface
//! wraps its own chrome; the submit path, masking, and reset live here.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::models::{AskUserState, PendingSendsState, SubQuestion, ToastState};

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
pub(crate) fn nav_prev(_answers: &[String], current: usize) -> usize {
    current.saturating_sub(1)
}

/// Next question for Right-arrow nav. Free movement regardless of answered
/// state, clamped at the last question (no wrap).
pub(crate) fn nav_next(answers: &[String], current: usize) -> usize {
    let last = answers.len().saturating_sub(1);
    (current + 1).min(last)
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

/// Whether the window keydown listener should act. A closed `popover="auto"`
/// panel hides via display:none without unmounting, so gate on visibility —
/// else keys could silently advance/submit a stepper the user never saw.
pub(crate) fn stepper_keys_enabled(surface_visible: bool) -> bool {
    surface_visible
}

/// A credential ask: any `purpose` ending in `_credential`. Drives the masked
/// input + lock affordance so the user knows the field holds a secret.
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

/// Fulfill an `ask_user` callback: sends `answer` as a priority message
/// tagged with `callback_id`, with an optimistic bubble (masked for
/// credentials) that rolls back on error. No-ops on empty answer or mid-send.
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
    let bubble = if is_credential {
        format!("\u{1F512} {}", "\u{2022}".repeat(8))
    } else {
        answer.clone()
    };
    // Priority send: never queued, so executing-at-send is irrelevant.
    let send_id = pending_sends
        .write()
        .push(agent_id.clone(), bubble, true, false);
    wasm_bindgen_futures::spawn_local(async move {
        match crate::net::api::send_priority_message(&agent_id, &answer, &[], Some(&callback_id))
            .await
        {
            Ok(()) => {
                let mut st = ask_user.write();
                st.pending.retain(|q| q.callback_id != callback_id);
                st.deferred.remove(&callback_id);
                st.release_submit(&callback_id);
            }
            Err(e) => {
                // Flip the bubble to an inline error rather than a transient toast alone.
                pending_sends.write().mark_failed(send_id);
                // Free the dedup claim so the user can retry.
                ask_user.write().release_submit(&callback_id);
                crate::helpers::errors::report_api_error(&mut toasts, "Send reply", e);
                sending.set(false);
            }
        }
    });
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
) -> Element {
    let ask_user = use_context::<Signal<AskUserState>>();
    let pending_sends = use_context::<Signal<PendingSendsState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let mut reply_text = use_signal(String::new);
    let mut sending = sending;

    // Reset per-question state on reuse: `key` doesn't force a remount of a
    // singleton component, so a stale draft/`sending` flag would otherwise
    // carry into the next question.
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

    // Enter sends, Shift+Enter inserts a newline (matches MessageInput).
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
                                // Background/border in Tailwind classes, not inline
                                // `style` — an inline color would beat `hover:`.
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

/// Submit a batched ask's combined answer: one priority message tagged with
/// the batch `callback_id`, carrying the JSON `[{question,answer}, …]`
/// payload. No masking branch — batches never carry a credential purpose.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_batched_answer(
    mut ask_user: Signal<AskUserState>,
    mut pending_sends: Signal<PendingSendsState>,
    mut toasts: Signal<ToastState>,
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
    // Priority send: never queued, so executing-at-send is irrelevant.
    let send_id = pending_sends
        .write()
        .push(agent_id.clone(), bubble, true, false);
    wasm_bindgen_futures::spawn_local(async move {
        match crate::net::api::send_priority_message(&agent_id, &payload, &[], Some(&callback_id))
            .await
        {
            Ok(()) => {
                let mut st = ask_user.write();
                st.pending.retain(|q| q.callback_id != callback_id);
                st.deferred.remove(&callback_id);
                st.release_submit(&callback_id);
            }
            Err(e) => {
                // Flip the bubble to an inline error rather than a transient toast alone.
                pending_sends.write().mark_failed(send_id);
                // Free the dedup claim so the user can retry.
                ask_user.write().release_submit(&callback_id);
                crate::helpers::errors::report_api_error(&mut toasts, "Send reply", e);
                sending.set(false);
            }
        }
    });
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
    // to gate on visibility (a closed popover keeps the form mounted but
    // display:none, where the listener must NOT act).
    let mut root_el = use_signal(|| None::<web_sys::Element>);
    let mut current_cb = use_signal(String::new);
    if *current_cb.read() != callback_id {
        current_cb.set(callback_id.clone());
        answers.set(vec![String::new(); n]);
        current.set(0);
        highlighted_option.set(0);
        hl_question.set(usize::MAX);
        subs_sig.set(sub_questions.clone());
        agent_sig.set(agent_id.clone());
        cb_sig.set(callback_id.clone());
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
    // already-selected option, else the first.
    let default_hl = cur_sub
        .options
        .iter()
        .position(|o| *o == cur_answer)
        .unwrap_or(0);
    if *hl_question.read() != cur {
        hl_question.set(cur);
        highlighted_option.set(default_hl);
    }
    // Read into a var (subscribes this render) and clamp defensively.
    let hl = highlighted_option().min(cur_sub.options.len().saturating_sub(1));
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
        } else if let Ok(mut cur) = current.try_write() {
            *cur = step.next;
        }
    };

    // Commit option `opt_index` into `answers`, then advance. Single select path
    // shared by button onclick and keyboard Enter; `try_*` so it is safe from
    // the window listener too.
    let select_option = move |opt_index: usize| {
        let Ok(c) = current.try_read().map(|c| *c) else {
            return;
        };
        let opt = match subs_sig.try_read() {
            Ok(s) => s.get(c).and_then(|q| q.options.get(opt_index)).cloned(),
            Err(_) => return,
        };
        let Some(opt) = opt else {
            return;
        };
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
                // Bail while hidden: a closed popover keeps the form mounted but
                // display:none (offset_parent None); acting would swallow
                // arrows/Enter globally and advance a stepper no one can see.
                let visible = root_el
                    .try_read()
                    .ok()
                    .and_then(|g| (*g).clone())
                    .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
                    .map(|el| el.offset_parent().is_some())
                    .unwrap_or(false);
                if !stepper_keys_enabled(visible) {
                    return;
                }
                let key = kev.key();
                let editable = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.active_element())
                    .map(|el| {
                        let tag = el.tag_name().to_ascii_lowercase();
                        tag == "input" || tag == "textarea"
                    })
                    .unwrap_or(false);

                // Left/Right: free question navigation.
                let nav = arrow_nav_decision(&key, editable);
                if nav != ArrowNav::Ignore {
                    // Stop the page/canvas from also scrolling/panning.
                    kev.prevent_default();
                    let Ok(a) = answers.try_read().map(|a| a.clone()) else {
                        return;
                    };
                    let Ok(c) = current.try_read().map(|c| *c) else {
                        return;
                    };
                    let next = match nav {
                        ArrowNav::Prev => nav_prev(&a, c),
                        ArrowNav::Next => nav_next(&a, c),
                        ArrowNav::Ignore => return,
                    };
                    if let Ok(mut cur) = current.try_write() {
                        *cur = next;
                    }
                    return;
                }

                // Up/Down/Enter: highlight + select on the CURRENT option
                // question, resolved from live signals (not registration-time state).
                let Ok(c) = current.try_read().map(|c| *c) else {
                    return;
                };
                let (is_option, n_opts) = match subs_sig.try_read() {
                    Ok(s) => s
                        .get(c)
                        .map(|q| (!q.options.is_empty(), q.options.len()))
                        .unwrap_or((false, 0)),
                    Err(_) => return,
                };
                let hl = highlighted_option.try_read().map(|h| *h).unwrap_or(0);
                let act = option_key_decision(&key, n_opts, hl, editable, is_option);
                // Prevent default even at a clamped boundary: no page scroll, and
                // Enter must not also fire a focused button's native activation.
                if is_option
                    && !editable
                    && matches!(key.as_str(), "ArrowUp" | "ArrowDown" | "Enter")
                {
                    kev.prevent_default();
                }
                match act {
                    OptionKeyAction::MovePrev => {
                        if let Ok(mut h) = highlighted_option.try_write() {
                            *h = h.saturating_sub(1);
                        }
                    }
                    OptionKeyAction::MoveNext => {
                        if let Ok(mut h) = highlighted_option.try_write() {
                            *h = (*h + 1).min(n_opts.saturating_sub(1));
                        }
                    }
                    OptionKeyAction::Select => sel(hl),
                    OptionKeyAction::Ignore => {}
                }
            });
            listener.borrow_mut().push(handle);
        });
    }
    use_drop(move || {
        listener.borrow_mut().clear();
    });

    // Enter commits + advances (same path and guards as the Next/Send button);
    // Shift+Enter falls through to a newline.
    let on_textarea_keydown = {
        let mut adv = do_advance;
        move |evt: KeyboardEvent| {
            if evt.key() != Key::Enter || evt.modifiers().shift() {
                return;
            }
            evt.prevent_default();
            let empty = answers
                .read()
                .get(cur)
                .map(|a| a.trim().is_empty())
                .unwrap_or(true);
            if sending() || empty {
                return;
            }
            adv();
        }
    };

    rsx! {
        div {
            class: "flex flex-col gap-3",
            // Capture the root so the window listener can gate on visibility.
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
                        // Offset cream ring marks the current chip — readable even
                        // on the gold answered fill, where a gold border vanishes.
                        style: if idx == cur {
                            "box-shadow: 0 0 0 1px var(--color-bg), 0 0 0 3px var(--color-cream);"
                        } else {
                            // Explicit reset: an empty style string doesn't reliably
                            // clear a prior inline box-shadow on reconcile.
                            "box-shadow: none;"
                        },
                        // Only sending locks chips; submission is gated elsewhere.
                        disabled: sending(),
                        onclick: move |_| current.set(idx),
                        span {
                            class: "font-mono",
                            if checks.get(idx).copied().unwrap_or(false) {
                                "\u{2713}"
                            } else {
                                "{idx + 1}"
                            }
                        }
                        span { "{crate::helpers::format::truncate_text(&sub.question, 16)}" }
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
                div {
                    class: "text-gray-200 text-xs break-words font-medium",
                    "{cur_sub.question}"
                }
                if !cur_sub.options.is_empty() {
                    div {
                        class: "flex flex-col gap-1.5",
                        for (opt_idx, option) in cur_sub.options.iter().enumerate() {
                            {
                                let opt_text = option.clone();
                                let selected = cur_answer == opt_text;
                                let highlighted = opt_idx == hl;
                                let mut sel = select_option;
                                rsx! {
                                    button {
                                        key: "{opt_idx}",
                                        class: "text-left px-3 py-1.5 rounded text-xs cursor-pointer border transition-colors disabled:opacity-50 disabled:cursor-not-allowed",
                                        // Selected wins (filled gold); else the keyboard
                                        // highlight gets a solid amber border.
                                        class: if selected {
                                            "text-bg bg-gold border-gold"
                                        } else if highlighted {
                                            "text-cream bg-amber/15 border-amber"
                                        } else {
                                            "text-cream bg-amber/15 border-amber/40 hover:bg-amber/25 hover:border-amber/60"
                                        },
                                        // Offset cream ring marks the keyboard highlight;
                                        // keyed on `highlighted` alone so it still reads
                                        // when the highlighted option is also selected.
                                        style: if highlighted {
                                            "box-shadow: 0 0 0 1px var(--color-bg), 0 0 0 3px var(--color-cream);"
                                        } else {
                                            // Explicit reset: an empty style string doesn't
                                            // reliably clear a prior inline box-shadow.
                                            "box-shadow: none;"
                                        },
                                        disabled: sending(),
                                        onclick: move |_| {
                                            // Sync the highlight so mouse + keyboard agree.
                                            highlighted_option.set(opt_idx);
                                            sel(opt_idx);
                                        },
                                        "{option}"
                                    }
                                }
                            }
                        }
                    }
                } else {
                    textarea {
                        class: "w-full px-2 py-1.5 rounded bg-gray-800 border border-gray-700 text-xs text-gray-200 placeholder:text-gray-500 resize-none focus:outline-none focus:border-amber",
                        rows: "2",
                        placeholder: "Type a reply… (Enter to send, Shift+Enter for newline)",
                        value: "{cur_answer}",
                        disabled: sending(),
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
        // Answered q0; q1 and q2 still open → advance to q1, not done.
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
        // Every slot filled → completion, caller submits; index holds.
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
        // On the last question with an earlier one still open: wrap to it.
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
        // Last open gap filled → all_done → the action submits the batch.
        let last = answers(&["x", "y", "z"]);
        assert!(advance_after_answer(&last, 2).all_done);
    }

    #[test]
    fn nav_prev_moves_one_left_regardless_of_answered_state() {
        let a = answers(&["", "", "", ""]);
        // Free movement: Left steps to the adjacent index even when unanswered.
        assert_eq!(nav_prev(&a, 3), 2);
        assert_eq!(nav_prev(&a, 1), 0);
        // From the first question Left clamps — stay at 0, no wrap.
        assert_eq!(nav_prev(&a, 0), 0);
    }

    #[test]
    fn nav_next_moves_one_right_regardless_of_answered_state() {
        let a = answers(&["", "", "", ""]);
        // Free movement: Right can land on an unanswered question.
        assert_eq!(nav_next(&a, 0), 1);
        assert_eq!(nav_next(&a, 2), 3);
        // From the last question Right clamps — stay at n-1, no wrap.
        assert_eq!(nav_next(&a, 3), 3);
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
    fn stepper_keys_gated_on_surface_visibility() {
        // Hidden surface processes no keys; visible resumes handling.
        assert!(!stepper_keys_enabled(false));
        assert!(stepper_keys_enabled(true));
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
        // A different callback is unaffected.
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
