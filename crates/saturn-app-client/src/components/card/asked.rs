//! "Asked" tab on the agent panel — surfaces every question asked of this
//! agent in the session, from any user or agent.

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::components::shell::question_answer::QuestionText;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::{friendly_callback_reason, relative_time, truncate_text};
use crate::helpers::markdown::render_markdown;
use crate::models::StreamingState;
use crate::models::{
    AgentNode, AskedQuestion, AskedQuestionStatus, AskedQuestionsState, Asker, CurrentUserState,
    DraftsState, GraphState, ToastKind, ToastState, UiState, UsersState, ASKED_PAGE_SIZE,
};
use crate::net::api;

const ASKED_COMPOSER_MIN_HEIGHT: f64 = 48.0;
const ASKED_COMPOSER_MAX_HEIGHT: f64 = 360.0;

#[component]
pub fn AskedQuestionsView(agent_id: String) -> Element {
    let mut asked = use_context::<Signal<AskedQuestionsState>>();
    let graph = use_context::<Signal<GraphState>>();
    let users = use_context::<Signal<UsersState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    // Stale-hook reset — the panel reuses this component across agent switches.
    let mut current_agent = use_signal(String::new);
    let mut loading = use_signal(|| false);
    let mut load_failed = use_signal(|| false);
    let mut retry_nonce = use_signal(|| 0u64);
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        loading.set(false);
        load_failed.set(false);
    }

    // Backfill page 0 once per agent, re-run on switch/RETRY via tracker+nonce
    // deps; `initial_loaded` blocks re-fetch after, live SSE keeps it current.
    let _backfill = use_resource(move || {
        let id = current_agent.read().clone();
        let _retry = retry_nonce();
        async move {
            if id.is_empty() || id.starts_with("local-") {
                return;
            }
            let done = asked
                .read()
                .pages
                .get(&id)
                .map(|p| p.initial_loaded)
                .unwrap_or(false);
            if done {
                return;
            }
            match api::fetch_asked_questions(&id, ASKED_PAGE_SIZE as u32, 0).await {
                Ok(rows) => {
                    let fetched: Vec<AskedQuestion> = rows.into_iter().map(Into::into).collect();
                    asked.write().hydrate_page(id, fetched, ASKED_PAGE_SIZE);
                    if let Ok(mut f) = load_failed.try_write() {
                        *f = false;
                    }
                }
                Err(e) => {
                    report_api_error(&mut toasts, "Load asked questions", e);
                    // Without this flag empty state reads "Loading…" forever (no
                    // dependency to re-run on) — surface RETRY instead.
                    if let Ok(mut f) = load_failed.try_write() {
                        *f = true;
                    }
                }
            }
        }
    });

    // Re-renders only on invalidations affecting this agent, not every callback.
    let _inv = asked
        .read()
        .invalidations
        .get(&agent_id)
        .copied()
        .unwrap_or(0);

    let entries: Vec<AskedQuestion> = asked
        .read()
        .by_target
        .get(&agent_id)
        .cloned()
        .unwrap_or_default();
    let (initial_loaded, has_more) = {
        let a = asked.read();
        a.pages
            .get(&agent_id)
            .map(|p| (p.initial_loaded, p.has_more))
            .unwrap_or((false, false))
    };

    if entries.is_empty() {
        // Three empty states: backfill failed, still backfilling, genuinely none.
        if load_failed() {
            return rsx! {
                div {
                    class: "p-6 text-center text-xs text-gray-500 italic",
                    "Couldn't load asked questions."
                    button {
                        class: "block mx-auto mt-2 font-mono text-[11px] font-bold px-3 py-1 border border-gray-600 text-gray-300 hover:border-gold hover:text-gold transition-colors not-italic",
                        style: "letter-spacing: 0.18em; border-radius: 2px;",
                        onclick: move |_| {
                            load_failed.set(false);
                            retry_nonce += 1;
                        },
                        "RETRY"
                    }
                }
            };
        }
        let msg = if initial_loaded {
            "No questions have been asked of this agent yet."
        } else {
            "Loading…"
        };
        return rsx! {
            div { class: "p-6 text-center text-xs text-gray-500 italic", "{msg}" }
        };
    }

    // Most recent first.
    let mut entries_sorted = entries;
    entries_sorted.sort_by(|a, b| {
        b.asked_at
            .partial_cmp(&a.asked_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let me_id = current_user.read().user.as_ref().map(|u| u.id.clone());

    // Fetch-on-scroll: older pages append below (list is newest-first).
    // Offset pagination + `hydrate_page` dedup keep concurrent live inserts safe.
    let scroll_id = format!("asked-scroll-{agent_id}");
    let scroll_id_for_handler = scroll_id.clone();
    let scroll_agent = agent_id.clone();
    let onscroll = move |_evt: Event<ScrollData>| {
        if loading() || !has_more || scroll_agent.starts_with("local-") {
            return;
        }
        let Some(el) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&scroll_id_for_handler))
        else {
            return;
        };
        if el.scroll_top() + el.client_height() < el.scroll_height() - 60 {
            return;
        }
        let next_offset = asked
            .read()
            .pages
            .get(&scroll_agent)
            .map(|p| p.next_offset)
            .unwrap_or(0);
        loading.set(true);
        let id = scroll_agent.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_asked_questions(&id, ASKED_PAGE_SIZE as u32, next_offset as u32).await
            {
                Ok(rows) => {
                    let fetched: Vec<AskedQuestion> = rows.into_iter().map(Into::into).collect();
                    asked.write().hydrate_page(id, fetched, ASKED_PAGE_SIZE);
                }
                Err(e) => report_api_error(&mut toasts, "Load older asked questions", e),
            }
            if let Ok(mut l) = loading.try_write() {
                *l = false;
            }
        });
    };

    rsx! {
        div {
            id: "{scroll_id}",
            class: "h-full overflow-y-auto p-3 space-y-3",
            onscroll,
            for q in entries_sorted {
                AskedQuestionCard {
                    key: "{q.callback_id}",
                    question: q,
                    me_id: me_id.clone(),
                    graph_snapshot: graph,
                    users_snapshot: users,
                }
            }
            if loading() {
                div {
                    class: "py-3 text-center text-[10px] text-gray-500 italic",
                    "loading older…"
                }
            }
        }
    }
}

#[component]
fn AskedQuestionCard(
    question: AskedQuestion,
    me_id: Option<String>,
    graph_snapshot: Signal<GraphState>,
    users_snapshot: Signal<UsersState>,
) -> Element {
    let mut ui = use_context::<Signal<UiState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut continuing = use_signal(|| false);

    // Forks the ask into a standalone agent; needs terminal content to carry
    // over, so pending asks (nothing settled yet) can't fork.
    let can_continue = matches!(
        question.status,
        AskedQuestionStatus::Resolved { .. } | AskedQuestionStatus::Failed { .. }
    );
    let fork_id = question.fork_id.clone();

    let (asker_label, asker_color, is_me) = match &question.asker {
        Asker::User(uid) => {
            let label = users_snapshot
                .read()
                .users
                .get(uid)
                .map(|u| u.display_name.clone())
                .unwrap_or_else(|| truncate_text(uid, 8));
            let color = crate::helpers::color::user_color(uid).to_string();
            let me = me_id.as_deref() == Some(uid.as_str());
            (label, color, me)
        }
        Asker::Agent(aid) => {
            let label = graph_snapshot
                .read()
                .nodes
                .get(aid)
                .map(|n: &AgentNode| n.title.clone())
                .unwrap_or_else(|| truncate_text(aid, 8));
            (label, "#94a3b8".to_string(), false)
        }
        // Scheduled ephemeral fork — surfaced only by the backfill, no live SSE.
        Asker::System => ("system".to_string(), "#7c8699".to_string(), false),
    };

    let asker_kind_label = match &question.asker {
        Asker::User(_) if is_me => "you",
        Asker::User(_) => "user",
        Asker::Agent(_) => "agent",
        Asker::System => "schedule",
    };

    let asked_seconds = question.asked_at / 1000.0;
    let asked_relative = relative_time(asked_seconds);

    rsx! {
        div {
            class: "rounded border border-gray-700 bg-gray-800/60 overflow-hidden",

            div {
                class: "flex items-center justify-between px-3 py-1.5 bg-gray-800 border-b border-gray-700 text-xs",
                div {
                    class: "flex items-center gap-1.5 min-w-0",
                    span {
                        class: "font-medium truncate",
                        style: "color: {asker_color};",
                        "{asker_label}"
                    }
                    span {
                        class: "text-gray-500",
                        "({asker_kind_label})"
                    }
                }
                span {
                    class: "text-gray-500 shrink-0",
                    "{asked_relative}"
                }
            }

            // Empty-input guard avoids a zero-height padding block.
            if !question.question.is_empty() {
                QuestionText {
                    text: question.question.clone(),
                    class: "px-3 py-2 text-sm text-gray-200 break-words",
                }
            }

            if !question.options.is_empty() {
                div {
                    class: "px-3 pb-2 text-xs text-gray-400",
                    "Options: "
                    span { class: "text-gray-300", "{question.options.join(\", \")}" }
                }
            }

            StatusBlock { status: question.status, fork_id: question.fork_id.clone() }

            // New forked agent arrives via SSE; focus it on success.
            if can_continue {
                div {
                    class: "px-3 py-1.5 border-t border-gray-700 bg-gray-800/40 flex justify-end",
                    button {
                        class: "font-mono text-[10px] font-bold px-2.5 py-1 border transition-colors",
                        style: "letter-spacing: 0.14em; border-radius: 2px;",
                        class: if continuing() {
                            "text-mute/60 border-gray-700 bg-transparent cursor-not-allowed"
                        } else {
                            "text-gray-300 border-gray-600 hover:border-gold hover:text-gold"
                        },
                        disabled: continuing(),
                        onclick: move |_| {
                            if continuing() {
                                return;
                            }
                            continuing.set(true);
                            let fork = fork_id.clone();
                            wasm_bindgen_futures::spawn_local(async move {
                                let res = api::continue_conversation(&fork, None).await;
                                if let Ok(mut c) = continuing.try_write() {
                                    *c = false;
                                }
                                match res {
                                    Ok(agent) => {
                                        let mut ui_w = ui.write();
                                        ui_w.selected_node = Some(agent.id.clone());
                                        ui_w.agent_panel_open = true;
                                        drop(ui_w);
                                        toasts.write().push(
                                            ToastKind::Success,
                                            "Continued conversation in a new agent".to_string(),
                                        );
                                    }
                                    Err(e) => {
                                        report_api_error(&mut toasts, "Continue conversation", e)
                                    }
                                }
                            });
                        },
                        if continuing() { "FORKING…" } else { "CONTINUE CONVERSATION →" }
                    }
                }
            }
        }
    }
}

#[component]
fn StatusBlock(status: AskedQuestionStatus, fork_id: String) -> Element {
    // A fork's answer IS its output, so the live stream is the answer forming.
    // Resolved cards skip the read so they stop re-rendering on stream chunks.
    let streaming = use_context::<Signal<StreamingState>>();
    let pending = matches!(status, AskedQuestionStatus::Pending);
    let live = pending
        .then(|| streaming.read().streams.get(&fork_id).cloned())
        .flatten();

    // `stream_end` clears the buffer at every tool round and just before the
    // answer lands; holding the last text keeps the panel from blinking back
    // to "thinking…" mid-answer. Reset when the card switches forks.
    let mut last_seen = use_signal(String::new);
    let mut shown_fork = use_signal(String::new);
    if *shown_fork.read() != fork_id {
        shown_fork.set(fork_id.clone());
        last_seen.set(String::new());
    }
    if let Some(text) = live.as_ref().filter(|t| !t.trim().is_empty()) {
        if *last_seen.read() != *text {
            last_seen.set(text.clone());
        }
    }
    let held = last_seen.read().clone();
    let partial = pending.then_some(held).filter(|t| !t.is_empty());

    match status {
        AskedQuestionStatus::Pending => match partial {
            Some(text) if !text.trim().is_empty() => rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40",
                    div {
                        class: "flex items-center gap-2 text-[10px] text-blue-300/80 uppercase tracking-wide mb-1",
                        span { class: "inline-block w-1.5 h-1.5 rounded-full bg-blue-400 animate-pulse" }
                        "answering"
                    }
                    div { class: "text-sm text-gray-100 break-words whitespace-pre-wrap", "{text}" }
                }
            },
            _ => rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40 text-xs text-blue-300 italic flex items-center gap-2",
                    span { class: "inline-block w-1.5 h-1.5 rounded-full bg-blue-400 animate-pulse" }
                    "thinking…"
                }
            },
        },
        AskedQuestionStatus::Resolved {
            response,
            options,
            at,
        } => {
            let at_seconds = at / 1000.0;
            let at_rel = relative_time(at_seconds);
            rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40",
                    div {
                        class: "flex items-center justify-between text-[10px] text-gray-500 mb-1",
                        span { class: "uppercase tracking-wide text-green-400/80", "answered" }
                        span { "{at_rel}" }
                    }
                    if !response.is_empty() {
                        div {
                            class: "text-sm text-gray-100 break-words",
                            {render_markdown(&response)}
                        }
                    }
                    if !options.is_empty() {
                        div {
                            class: "mt-1 text-[10px] text-gray-500",
                            "from options: {options.join(\", \")}"
                        }
                    }
                }
            }
        }
        AskedQuestionStatus::Failed { reason, at } => {
            let at_seconds = at / 1000.0;
            let at_rel = relative_time(at_seconds);
            let friendly = friendly_callback_reason(&reason).to_string();
            rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-red-950/30",
                    div {
                        class: "flex items-center justify-between text-[10px] text-gray-500 mb-1",
                        span { class: "uppercase tracking-wide text-red-400/80", "failed" }
                        span { "{at_rel}" }
                    }
                    div {
                        class: "text-sm text-red-200",
                        "{friendly}"
                    }
                }
            }
        }
    }
}

/// Bottom-bar composer for the Asked tab (replaces `MessageInput`). Posts to
/// `/agents/{id}/ask`; the answer arrives via SSE as an `AskedQuestionCard`.
/// No attachments/priority/options — the ask endpoint doesn't take them.
#[component]
pub fn AskedComposer(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut ui = use_context::<Signal<UiState>>();

    // Draft lives in the app-lifetime store, keyed per agent, so it survives
    // panel unmounts and agent switches.
    let mut drafts = use_context::<Signal<DraftsState>>();
    let mut submitting = use_signal(|| false);

    // Stale-hook reset — component is reused across agent switches.
    let mut aid = use_signal(|| agent_id.clone());
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
        submitting.set(false);
    }

    // `do_send` is moved into two closures (keydown + click), so it must be
    // Copy — meaning it can only capture Copy values (Signals qualify).
    let mut do_send = move || {
        let target = aid.read().clone();
        let q = drafts.read().ask_text(&target).trim().to_string();
        if q.is_empty() || submitting() {
            return;
        }
        submitting.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            let result = api::ask_agent(&target, &q, &[]).await;
            if let Ok(mut s) = submitting.try_write() {
                *s = false;
            }
            match result {
                Ok(_) => {
                    let title = graph
                        .read()
                        .nodes
                        .get(&target)
                        .map(|n| n.title.clone())
                        .unwrap_or_else(|| target.clone());
                    toasts
                        .write()
                        .push(ToastKind::Info, format!("Asked {title}…"));
                    if let Ok(mut d) = drafts.try_write() {
                        d.clear_ask(&target);
                    }
                }
                Err(e) => {
                    report_api_error(&mut toasts, "Ask agent", e);
                }
            }
        });
    };

    // Auto-grow, deferred to rAF so the new value is in the DOM before measuring.
    let textarea_id_for_effect = format!("asked-composer-{}", aid.read());
    use_effect(move || {
        let _ = drafts.read();
        let _ = aid.read();
        let id = textarea_id_for_effect.clone();
        let cb = Closure::once(move || {
            if let Some(ta) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&id))
                .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
            {
                let style = ta.style();
                let _ = style.set_property("height", "auto");
                let scroll_h = ta.scroll_height() as f64;
                let clamped = scroll_h.clamp(ASKED_COMPOSER_MIN_HEIGHT, ASKED_COMPOSER_MAX_HEIGHT);
                let _ = style.set_property("height", &format!("{clamped}px"));
            }
        });
        if let Some(win) = web_sys::window() {
            let _ = win.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
    });

    let textarea_id = format!("asked-composer-{}", aid.read());
    let question_text = drafts.read().ask_text(&agent_id).to_string();
    // SEND stays armed even when empty (do_send no-ops on empty); only
    // gated on in-flight to avoid a second ask mid-await.
    let can_send = !submitting();

    rsx! {
        div {
            class: "p-2 border-t border-gray-700",
            textarea {
                id: "{textarea_id}",
                class: "w-full bg-gray-800 text-gray-200 text-xs p-2 rounded resize-none border border-gray-600 focus:border-blue-500 focus:outline-none overflow-y-auto",
                style: "min-height: {ASKED_COMPOSER_MIN_HEIGHT}px; max-height: {ASKED_COMPOSER_MAX_HEIGHT}px;",
                placeholder: "Ask a one-off question (Enter to send, Shift+Enter for newline)",
                value: "{question_text}",
                oninput: move |evt| {
                    let id = aid.read().clone();
                    drafts.write().set_ask_text(&id, evt.value());
                },
                onkeydown: move |evt| {
                    // Esc closes the panel; duplicates the window-level handler,
                    // which skips a focused textarea.
                    if evt.key() == Key::Escape {
                        evt.prevent_default();
                        let mut ui_w = ui.write();
                        if ui_w.agent_launcher_open {
                            ui_w.agent_launcher_open = false;
                        } else if ui_w.creating_node.is_some() {
                            ui_w.creating_node = None;
                        } else if ui_w.agent_panel_open || ui_w.sidebar_open {
                            ui_w.agent_panel_open = false;
                            ui_w.sidebar_open = false;
                        }
                        return;
                    }
                    if evt.key() == Key::Enter && !evt.modifiers().shift() {
                        evt.prevent_default();
                        do_send();
                    }
                },
            }
            div {
                class: "flex items-center justify-end mt-1",
                button {
                    class: "font-mono text-[11px] font-bold px-4 py-1.5 border transition-colors",
                    style: "letter-spacing: 0.18em; border-radius: 2px;",
                    class: if can_send {
                        "text-bg bg-gold border-gold hover:bg-amber hover:border-amber"
                    } else {
                        "text-mute/60 border-gray-700 bg-transparent cursor-not-allowed"
                    },
                    disabled: !can_send,
                    onclick: move |_| do_send(),
                    if submitting() { "SENDING…" } else { "SEND" }
                }
            }
        }
    }
}
