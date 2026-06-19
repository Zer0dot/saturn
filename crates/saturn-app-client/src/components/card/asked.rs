//! "Asked" tab on the agent panel — surfaces every question asked of this
//! agent in the session, from any user or agent. Path E of the
//! ephemeral-chat-surfacing exploration.

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::errors::report_api_error;
use crate::helpers::format::{friendly_callback_reason, relative_time, truncate_text};
use crate::helpers::markdown::render_markdown;
use crate::models::{
    AgentNode, AskedQuestion, AskedQuestionStatus, AskedQuestionsState, Asker, CurrentUserState,
    GraphState, ToastKind, ToastState, UiState, UsersState, ASKED_PAGE_SIZE,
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

    // Backfill page 0 once per agent when the tab opens. Reads the tracker +
    // retry nonce synchronously so the resource re-runs on agent switch
    // (CLAUDE.md stale-hooks) and on RETRY; `initial_loaded` guards re-fetch on
    // re-render, and live SSE keeps the slice current afterward.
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
                    // Without this flag the empty state would read "Loading…"
                    // forever — the resource has no changed dependency to re-run
                    // on, so surface the failure + a RETRY affordance instead.
                    if let Ok(mut f) = load_failed.try_write() {
                        *f = true;
                    }
                }
            }
        }
    });

    // Subscribe to this target's invalidation counter — re-renders only on
    // updates affecting *this* agent, not every callback in the session.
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
        // Three empty states: backfill failed (retryable), still backfilling
        // the first page, and genuinely none.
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

    // Fetch-on-scroll: older pages load as the user nears the bottom (the list
    // is newest-first, so older rows append below). Offset pagination + the
    // dedup in `hydrate_page` keep overlap from concurrent live inserts safe.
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

    // A continuation forks the ask into a standalone agent. Only meaningful once
    // the ask has terminal content to carry over (the answer, or — for a failed
    // ask — the conversation up to the question). Pending asks have nothing
    // settled to fork yet.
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

            // Header: asker + when asked.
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

            // Question body — markdown rendered (Saturn answers and the
            // questions that produce them frequently use lists, code, and
            // emphasis). Same helper used by chat history. Empty-input
            // guard avoids a zero-height padding block on an empty question.
            if !question.question.is_empty() {
                div {
                    class: "px-3 py-2 text-sm text-gray-200 break-words",
                    {render_markdown(&question.question)}
                }
            }

            // Options echo, if any.
            if !question.options.is_empty() {
                div {
                    class: "px-3 pb-2 text-xs text-gray-400",
                    "Options: "
                    span { class: "text-gray-300", "{question.options.join(\", \")}" }
                }
            }

            // Status / answer block.
            StatusBlock { status: question.status }

            // Fork this ask into a standalone agent that inherits the whole
            // conversation. The new agent arrives via SSE; we focus it on
            // success so the user lands in its panel.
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
fn StatusBlock(status: AskedQuestionStatus) -> Element {
    match status {
        AskedQuestionStatus::Pending => rsx! {
            div {
                class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40 text-xs text-blue-300 italic flex items-center gap-2",
                span { class: "inline-block w-1.5 h-1.5 rounded-full bg-blue-400 animate-pulse" }
                "thinking…"
            }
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

/// Bottom-bar composer mounted on the Asked tab in place of `MessageInput`.
/// Posts to `/agents/{id}/ask`; the answer arrives via SSE and lands in the
/// list above as a new `AskedQuestionCard`. No attachments / no Priority
/// toggle / no options field — the ask endpoint doesn't accept attachments,
/// the priority concept doesn't apply to a forked one-shot, and the
/// previously-modal options input crowded the bottom bar without earning
/// its keep.
#[component]
pub fn AskedComposer(agent_id: String) -> Element {
    let graph = use_context::<Signal<GraphState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut ui = use_context::<Signal<UiState>>();

    let mut question = use_signal(String::new);
    let mut submitting = use_signal(|| false);

    // Stale-hook reset — component is reused across agent switches.
    let mut aid = use_signal(|| agent_id.clone());
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
        question.set(String::new());
        submitting.set(false);
    }

    // `do_send` is called from both the keydown and click handlers, each of
    // which `move`s it into a closure. For that to compile twice, do_send
    // must be Copy — so it can only capture Copy values. All Signals are
    // Copy; the target title is recomputed from `graph` inside the async
    // block (also a Signal) rather than captured as an owned String.
    let mut do_send = move || {
        let q = question.read().trim().to_string();
        if q.is_empty() || submitting() {
            return;
        }
        submitting.set(true);
        let target = aid.read().clone();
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
                    if let Ok(mut q_sig) = question.try_write() {
                        q_sig.clear();
                    }
                }
                Err(e) => {
                    report_api_error(&mut toasts, "Ask agent", e);
                }
            }
        });
    };

    // Auto-grow effect — mirrors message_input.rs:444-470. Reruns whenever
    // the draft text changes or the agent switches. Deferred to rAF so the
    // textarea's new value is in the DOM before we measure scroll_height.
    let textarea_id_for_effect = format!("asked-composer-{}", aid.read());
    use_effect(move || {
        let _ = question.read();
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
    // Matches MessageInput: the SEND button stays armed/gold even when the
    // textarea is empty, and clicking with an empty question is a no-op
    // (do_send early-returns on `q.is_empty()`). Only gate on in-flight so
    // we don't fire a second ask while the first is mid-`await`.
    let can_send = !submitting();

    rsx! {
        div {
            class: "p-2 border-t border-gray-700",
            textarea {
                id: "{textarea_id}",
                class: "w-full bg-gray-800 text-gray-200 text-xs p-2 rounded resize-none border border-gray-600 focus:border-blue-500 focus:outline-none overflow-y-auto",
                style: "min-height: {ASKED_COMPOSER_MIN_HEIGHT}px; max-height: {ASKED_COMPOSER_MAX_HEIGHT}px;",
                placeholder: "Ask a one-off question (Enter to send, Shift+Enter for newline)",
                value: "{question}",
                oninput: move |evt| question.set(evt.value()),
                onkeydown: move |evt| {
                    // Esc closes the panel. Mirrors the non-executing branch
                    // of message_input.rs's Esc handler — the window-level
                    // handler skips when a textarea is focused, so we have
                    // to do it here. Asked composer doesn't interact with
                    // agent execution, so no stop-agent branch needed.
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
