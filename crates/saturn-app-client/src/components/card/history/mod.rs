use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use self::items::{build_display_items, optimistic_sender, SenderInfo};
use self::render::{HistoryItemRow, StreamingPreview};
use crate::helpers::color::user_color;
use crate::helpers::files::parse_file_refs;
use crate::helpers::format::relative_time;
use crate::helpers::hooks::use_tick;
use crate::helpers::typewriter::{start_typewriter, TypewriterSignals};
use crate::models::{
    merge_history_entries, CurrentUserState, FilesState, GraphState, HistoryEntry,
    HistoryStreamState, PendingSend, PendingSendsState, SimState, StreamingState, ToastState,
    UiState,
};
use crate::net::api;

mod items;
mod render;

#[component]
pub fn HistoryView(agent_id: String) -> Element {
    let sim = use_context::<Signal<SimState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut files_state = use_context::<Signal<FilesState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let batch_size = sim.read().params.history_batch_size;

    let mut entries = use_signal(Vec::<HistoryEntry>::new);
    let mut offset = use_signal(|| 0u32);
    let mut all_loaded = use_signal(|| false);
    let mut loading = use_signal(|| false);
    let mut initial_loaded = use_signal(|| false);
    let mut needs_scroll_bottom = use_signal(|| false);
    let mut history_stream = use_context::<Signal<HistoryStreamState>>();
    let mut is_at_bottom = use_signal(|| true);
    let mut current_agent = use_signal(String::new);
    let mut last_invalidation = use_signal(|| 0u64);
    let scroll_id = format!("history-scroll-{}", agent_id);
    let streaming = use_context::<Signal<StreamingState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    // Two-buffer typewriter: `stream_target` = full SSE text so far,
    // `stream_visible_len` (chars) = what's rendered; `typewriter_anim_id` is
    // the rAF loop's cancellation token.
    let mut stream_target = use_signal(|| Option::<String>::None);
    let mut stream_visible_len = use_signal(|| 0usize);
    let mut typewriter_anim_id = use_signal(|| Option::<u64>::None);
    let mut last_pending_count = use_signal(|| 0usize);
    // Expanded entries (tool calls/responses, agent messages).
    let mut expanded_set = use_signal(std::collections::HashSet::<String>::new);

    let tick = use_tick(10_000);

    let mut reset_view_state = move || {
        entries.set(Vec::new());
        offset.set(0);
        all_loaded.set(false);
        loading.set(false);
        initial_loaded.set(false);
        needs_scroll_bottom.set(false);
        is_at_bottom.set(true);
        last_pending_count.set(0);
        stream_target.set(None);
        stream_visible_len.set(0);
        typewriter_anim_id.set(None);
        expanded_set.set(std::collections::HashSet::new());
    };

    // Reset state when agent changes (component is reused, not remounted)
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        reset_view_state();
        // Baseline invalidation counter so an old agent's bump doesn't refetch-loop.
        last_invalidation.set(
            history_stream
                .read()
                .invalidations
                .get(&agent_id)
                .copied()
                .unwrap_or(0),
        );
    }

    // On a structural rewrite bump (e.g. compaction), reset + re-fetch via REST.
    let aid_invalidation = agent_id.clone();
    use_effect(move || {
        let current = history_stream
            .read()
            .invalidations
            .get(&aid_invalidation)
            .copied()
            .unwrap_or(0);
        if current > last_invalidation() {
            last_invalidation.set(current);
            reset_view_state();
        }
    });

    // Initial fetch (re-runs when current_agent changes)
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            // Local drafts have no server-side history yet; skip the fetch.
            if id.is_empty() || id.starts_with("local-") || initial_loaded() {
                return;
            }
            loading.set(true);
            match api::fetch_history(&id, batch_size, 0).await {
                Ok(mut batch) => {
                    if (batch.len() as u32) < batch_size {
                        all_loaded.set(true);
                    }
                    // Drain SSE entries that arrived while REST was in flight; the seq-aware merge dedups against REST and slots stragglers into insertion order, closing the race where an SSE event outruns its own REST persistence.
                    let pending = history_stream.write().take(&id);
                    merge_history_entries(&mut batch, pending);
                    // Reconcile optimistic bubbles against the finalized user rows actually present in this batch, matched by body text. A whole-batch count would clear a still-queued standard send (no history row until its turn runs) that persists across a card re-open; matching drops only bubbles whose row landed — including one POSTed just before open that REST already returned.
                    let row_texts = user_row_texts(&batch);
                    if !row_texts.is_empty() {
                        pending_sends.write().reconcile_matching(&id, &row_texts);
                    }
                    // Populate FilesState from fetched entries; SSE covers live
                    // entries, this covers pre-session history on card open.
                    {
                        let mut fs = files_state.write();
                        for entry in &batch {
                            for fr in parse_file_refs(entry, &id) {
                                fs.insert_unique(fr);
                            }
                        }
                    }
                    let len = batch.len() as u32;
                    entries.set(batch);
                    offset.set(len);
                    initial_loaded.set(true);
                    needs_scroll_bottom.set(true);
                }
                Err(e) => {
                    crate::helpers::errors::report_api_error(&mut toasts, "Load chat history", e);
                }
            }
            loading.set(false);
        }
    });

    // use_effect fires before browser layout, so scrollHeight isn't accurate
    // yet; rAF defers the scroll until after layout/paint.
    let scroll_id_effect = scroll_id.clone();
    use_effect(move || {
        if needs_scroll_bottom() {
            needs_scroll_bottom.set(false);
            let sid = scroll_id_effect.clone();
            let cb = Closure::once(move || {
                scroll_to_bottom(&sid);
            });
            let window = web_sys::window().unwrap();
            let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
            cb.forget();
        }
    });

    // Scroll-to-entry request (e.g. from Files panel): if `ui.scroll_target`
    // matches this agent and is in the loaded batch, scroll it into view via
    // its `history-entry-{ts}` DOM id (set on each entry wrapper below).
    let aid_scroll_target = agent_id.clone();
    use_effect(move || {
        let target = ui.read().scroll_target.clone();
        let Some((tgt_agent, tgt_ts)) = target else {
            return;
        };
        if tgt_agent != aid_scroll_target || !initial_loaded() {
            return;
        }
        let tgt_ts_i64 = tgt_ts as i64;
        let has = entries
            .read()
            .iter()
            .any(|e| (e.created_at as i64) == tgt_ts_i64);
        if !has {
            // Not in the loaded batch — clear the target and give up for now.
            ui.write().scroll_target = None;
            return;
        }
        let element_id = format!("history-entry-{tgt_ts_i64}");
        let cb = Closure::once(move || {
            if let Some(win) = web_sys::window() {
                if let Some(doc) = win.document() {
                    if let Some(el) = doc.get_element_by_id(&element_id) {
                        // Align to bottom: the file-attachment marker sits at
                        // the bottom of its bubble; top-align would hide it.
                        el.scroll_into_view_with_bool(false);
                    }
                }
            }
        });
        if let Some(window) = web_sys::window() {
            let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
        }
        cb.forget();
        // Clear the target so we don't re-scroll on every re-render
        ui.write().scroll_target = None;
    });

    // Stream/drain/scroll share one effect (each branch no-ops if its input
    // is unchanged). Drain must run before the stream-shadow branch reads
    // `streaming.streams`, so stream_end + history_appended swap atomically.
    let aid_effect = agent_id.clone();
    use_effect(move || {
        // Drain branch: SSE buffer → entries. The seq-aware merge dedups on
        // per-row identity (not struct equality), so two identical messages
        // landing in the same epoch second both survive.
        if initial_loaded() && history_stream.read().has_pending(&aid_effect) {
            let pending = history_stream.write().take(&aid_effect);
            if !pending.is_empty() {
                let mut merged = entries.read().clone();
                let fresh: Vec<HistoryEntry> = merge_history_entries(&mut merged, pending);
                if !fresh.is_empty() {
                    // Drain releases one bubble per freshly-arrived user row only (the REST batch was already reconciled on initial load).
                    let user_msg_count = count_user_entries(&fresh);
                    if user_msg_count > 0 {
                        pending_sends.write().reconcile(&aid_effect, user_msg_count);
                    }

                    let new_count = fresh.len() as u32;
                    entries.set(merged);
                    offset.set(offset() + new_count);
                    // Atomic swap: finalized entry replaces the streaming
                    // bubble; clearing `typewriter_anim_id` cancels the rAF loop.
                    stream_target.set(None);
                    stream_visible_len.set(0);
                    typewriter_anim_id.set(None);
                    if is_at_bottom() {
                        needs_scroll_bottom.set(true);
                    }
                }
            }
        }

        // Stream-shadow: global streaming text → local target; typewriter rAF
        // loop paces `stream_visible_len` toward it (snap mode jumps straight).
        let text = streaming.read().streams.get(&aid_effect).cloned();
        if let Some(ref t) = text {
            let new_total_chars = t.chars().count();
            let prev_total_chars = stream_target
                .read()
                .as_ref()
                .map(|s| s.chars().count())
                .unwrap_or(0);
            if new_total_chars != prev_total_chars {
                stream_target.set(Some(t.clone()));
                let enabled = ui.read().typewriter_enabled;
                if !enabled {
                    stream_visible_len.set(new_total_chars);
                    if new_total_chars > prev_total_chars && is_at_bottom() {
                        needs_scroll_bottom.set(true);
                    }
                } else if typewriter_anim_id.read().is_none() {
                    // No loop running — kick one off; it self-bails on catch-up.
                    start_typewriter(
                        TypewriterSignals {
                            streaming,
                            ui,
                            stream_target,
                            visible_len: stream_visible_len,
                            anim_id: typewriter_anim_id,
                            needs_scroll: needs_scroll_bottom,
                            is_at_bottom,
                        },
                        aid_effect.clone(),
                    );
                }
                // If a loop is already running, it picks up the new target next tick.
            }
        }

        // Scroll only on a *change* in pending count; without the tracker,
        // every consolidated re-fire would self-trigger the scroll effect.
        let pending_count = pending_sends
            .read()
            .messages
            .iter()
            .filter(|s| s.agent_id == aid_effect)
            .count();
        let prev_pending = last_pending_count();
        if pending_count != prev_pending {
            last_pending_count.set(pending_count);
            if pending_count > prev_pending && is_at_bottom() {
                needs_scroll_bottom.set(true);
            }
        }
    });

    let aid2 = agent_id.clone();
    let scroll_id_scroll = scroll_id.clone();
    let onscroll = move |_evt: Event<ScrollData>| {
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        if let Some(el) = document.get_element_by_id(&scroll_id_scroll) {
            let scroll_top = el.scroll_top();
            let client_height = el.client_height();
            let scroll_height = el.scroll_height();
            let at_bottom = scroll_top + client_height >= scroll_height - 30;
            is_at_bottom.set(at_bottom);
            if scroll_top < 40 && !all_loaded() && !loading() && !aid2.starts_with("local-") {
                let id = aid2.clone();
                let sid = scroll_id_scroll.clone();
                loading.set(true);
                wasm_bindgen_futures::spawn_local(async move {
                    let current_offset = offset();
                    let bs = batch_size;
                    let old_height = {
                        let window = web_sys::window().unwrap();
                        let document = window.document().unwrap();
                        document
                            .get_element_by_id(&sid)
                            .map(|el| el.scroll_height())
                            .unwrap_or(0)
                    };

                    match api::fetch_history(&id, bs, current_offset).await {
                        Ok(batch) => {
                            if (batch.len() as u32) < bs {
                                all_loaded.set(true);
                            }
                            // Scan the older batch for file markers too
                            {
                                let mut fs = files_state.write();
                                for entry in &batch {
                                    for fr in parse_file_refs(entry, &id) {
                                        fs.insert_unique(fr);
                                    }
                                }
                            }
                            let new_count = batch.len() as u32;
                            // Merge the older page (first) with held entries through the seq-aware dedup: an append landing between page fetches shifts the DESC offset, so the page's newest rows can repeat the oldest held ones. Plain concat would double-render them.
                            let mut combined = batch;
                            merge_history_entries(&mut combined, entries.read().clone());
                            entries.set(combined);
                            // offset is the REST pagination cursor (rows fetched), independent of client-side dedup.
                            offset.set(current_offset + new_count);

                            // Restore scroll position after prepend
                            gloo_timers::future::TimeoutFuture::new(30).await;
                            let window = web_sys::window().unwrap();
                            let document = window.document().unwrap();
                            if let Some(el) = document.get_element_by_id(&sid) {
                                let new_height = el.scroll_height();
                                el.set_scroll_top(new_height - old_height);
                            }
                        }
                        Err(e) => {
                            crate::helpers::errors::report_api_error(
                                &mut toasts,
                                "Load older history",
                                e,
                            );
                        }
                    }
                    loading.set(false);
                });
            }
        }
    };

    let entry_list = entries.read().clone();
    // Read at the top level, not inside block-wrapped rsx below, or reactivity
    // tracking silently fails and the "Sending…" bubble only updates on
    // unrelated re-renders.
    let pending_for_agent: Vec<PendingSend> = pending_sends.read().for_agent(&agent_id);
    // `char_indices().nth(n)` gives a UTF-8-safe byte boundary at char `n`.
    // `None` = no active stream.
    let stream_text = {
        let target_read = stream_target.read();
        let n = stream_visible_len();
        target_read.as_ref().map(|t| {
            let cut = t.char_indices().nth(n).map(|(i, _)| i).unwrap_or(t.len());
            t[..cut].to_string()
        })
    };
    // Live reasoning (raw, no typewriter): auto-expanded "Thinking" block until
    // the turn finalizes and the collapsed history disclosure takes over.
    let stream_reasoning = streaming.read().reasoning.get(&agent_id).cloned();
    let has_stream_text = stream_text.as_ref().is_some_and(|t| !t.is_empty());
    let has_stream_reasoning = stream_reasoning.as_ref().is_some_and(|r| !r.is_empty());

    let graph_read = graph.read();
    let t = tick;
    let expanded_snapshot = expanded_set.read().clone();

    // Resolve current user info for sender attribution on human-sent messages.
    let current_user = use_context::<Signal<CurrentUserState>>();
    let sender_info = {
        let cu = current_user.read();
        match cu.user.as_ref() {
            Some(u) => SenderInfo {
                default_name: u.display_name.clone(),
                default_color: user_color(&u.id).to_string(),
                current_user_id: Some(u.id.clone()),
            },
            None => SenderInfo {
                default_name: "User".to_string(),
                // Saturn sky tone — fallback during the bootstrap window.
                default_color: "#7a92b0".to_string(),
                current_user_id: None,
            },
        }
    };

    // Agent title and status for labeling + executing indicator.
    let agent_node = graph_read.nodes.get(&agent_id);
    let agent_title = agent_node.map(|n| n.title.clone()).unwrap_or_default();
    let agent_executing =
        agent_node.is_some_and(|n| matches!(n.status, crate::models::AgentStatus::Executing));
    let agent_compacting = agent_node.is_some_and(|n| n.compacting);

    // Merges consecutive ToolCall + ToolResponse pairs into display items.
    let display_items = build_display_items(&entry_list, &graph_read, &sender_info);

    // Resolve the same name+color the finalized self-sent entry will use.
    let (optimistic_name, optimistic_color) = optimistic_sender(&sender_info);

    // Always-render + display:none toggle: conditional insert/remove during
    // the data-arrival cascade triggers HierarchyRequestError crashes.
    let initial_loading_display = if loading() && !initial_loaded() {
        ""
    } else {
        "display: none;"
    };
    let more_loading_display = if loading() && initial_loaded() {
        ""
    } else {
        "display: none;"
    };
    let empty_display = if entry_list.is_empty() && !loading() {
        ""
    } else {
        "display: none;"
    };

    // Reactivity-bound read (drives the conditional render below).
    let show_jump = !is_at_bottom();
    let scroll_id_jump = scroll_id.clone();
    let on_jump_click = move |_| {
        scroll_to_bottom(&scroll_id_jump);
        is_at_bottom.set(true);
    };

    rsx! {
        div {
            class: "relative h-full",

        div {
            id: "{scroll_id}",
            class: "h-full overflow-y-auto p-3 flex flex-col gap-1",
            onscroll: onscroll,

            p { class: "text-xs text-gray-500 text-center py-4", style: "{initial_loading_display}", "Loading history..." }
            p { class: "text-xs text-gray-500 text-center py-1", style: "{more_loading_display}", "Loading older messages..." }
            p { class: "text-xs text-gray-500 text-center py-4", style: "{empty_display}", "No history" }

            for (item_key, item) in display_items.iter() {
                HistoryItemRow {
                    key: "{item_key}",
                    item: item.clone(),
                    item_key: item_key.clone(),
                    agent_title: agent_title.clone(),
                    expanded_keys: expanded_snapshot.clone(),
                    tick: t,
                    on_toggle_key: {
                        let mut set = expanded_set;
                        move |key: String| {
                            let mut s = set.write();
                            if s.contains(&key) {
                                s.remove(&key);
                            } else {
                                s.insert(key);
                            }
                        }
                    },
                }
            }

            // Activity indicator. Compacting takes priority over generic executing (which hides while StreamingPreview takes over); amber matches the compaction ring on the node.
            if agent_compacting {
                div {
                    class: "flex justify-start",
                    div {
                        class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                        span { class: "text-amber animate-pulse", "●" }
                        "Compacting conversation…"
                    }
                }
            } else if agent_executing && !has_stream_text && !has_stream_reasoning {
                div {
                    class: "flex justify-start",
                    div {
                        class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                        span { class: "text-sky animate-pulse", "●" }
                        "Processing…"
                    }
                }
            }

            if has_stream_text || has_stream_reasoning {
                StreamingPreview {
                    text: stream_text.clone().unwrap_or_default(),
                    reasoning: stream_reasoning.clone(),
                }
            }

            // Optimistic sends render BELOW the activity indicator + streaming preview so on-screen order matches the conversation: a mid-turn send queues in the inbox and lands after the reply in flight. Non-priority sends to an executing agent show a dimmed "Sending…" bubble; idle-target and priority sends keep the instant sent look; failed POSTs flip to an inline error in place.
            for send in pending_for_agent.iter() {
                PendingSendBubble {
                    key: "pending-{send.id}",
                    send: send.clone(),
                    sender_name: optimistic_name.clone(),
                    sender_color: optimistic_color.clone(),
                    queued: send_is_queued(send.priority, agent_executing),
                }
            }
        }

        // Visible only when the user has scrolled up past the at-bottom threshold.
        if show_jump {
            button {
                class: "absolute bottom-3 left-1/2 -translate-x-1/2 px-3 py-1 bg-gray-800/95 hover:bg-gray-700 border border-gold/50 rounded-full shadow-lg text-[11px] text-cream flex items-center gap-1.5 backdrop-blur z-10",
                onclick: on_jump_click,
                span { class: "text-amber", "\u{2193}" }
                "Jump to latest"
            }
        }

        }
    }
}

fn scroll_to_bottom(id: &str) {
    let window = web_sys::window().unwrap();
    let document = window.document().unwrap();
    if let Some(el) = document.get_element_by_id(id) {
        let html_el: web_sys::HtmlElement = el.unchecked_into();
        html_el.set_scroll_top(html_el.scroll_height());
    }
}

/// Count entries authored by a human user (`from` = `"user:<id>:<name>"`). Each user row that lands releases one optimistic "sent" bubble via `PendingSendsState::reconcile`.
fn count_user_entries(entries: &[HistoryEntry]) -> usize {
    entries
        .iter()
        .filter(|e| e.from.as_deref().is_some_and(|f| f.starts_with("user")))
        .count()
}

/// Envelope-stripped body text of each human-authored row, for correlating optimistic "sent" bubbles to their finalized history rows by payload. A standard send still queued in the inbox has no row here yet, so its bubble is left standing.
fn user_row_texts(entries: &[HistoryEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.from.as_deref().is_some_and(|f| f.starts_with("user")))
        .filter_map(|e| user_row_body(&e.content))
        .collect()
}

/// Extract a user row's message body: the first text part, stripped of the
/// `[timestamp]\nFrom: …\nType: …\n\n` framing so it matches the raw payload of
/// the optimistic bubble. `None` when the row carries no text.
fn user_row_body(content: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let raw = match content {
        Value::Array(arr) => arr.iter().find_map(items::get_text)?,
        other => items::get_text(other)?,
    };
    Some(items::strip_envelope(raw).trim().to_string())
}

/// Whether an optimistic send renders in the queued "Sending…" style: a non-priority send to an executing agent waits in the inbox until the next turn, so showing it delivered would misrepresent order. Priority sends and any idle-target send dispatch immediately, keeping the instant sent look.
fn send_is_queued(priority: bool, agent_executing: bool) -> bool {
    !priority && agent_executing
}

/// One optimistic-send bubble; renders as a normal self-sent bubble (matching `ChatBubbleHuman`/is_me chrome) until the finalized history row swaps in. `queued` swaps the footer for a dimmed "Sending…" state; a failed POST shows an inline error with Dismiss (failed bubbles never reconcile, so Dismiss is the only way to clear one).
#[component]
fn PendingSendBubble(
    send: PendingSend,
    sender_name: String,
    sender_color: String,
    queued: bool,
) -> Element {
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let id = send.id;
    let bubble_opacity = if queued { "opacity-60" } else { "" };
    rsx! {
        div {
            class: "flex justify-end",
            if send.failed {
                div {
                    class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tr-sm bg-red-900/20 border border-red-900/40 text-xs",
                    div { class: "text-gray-200 break-words", "{send.payload}" }
                    div {
                        class: "flex items-center justify-end gap-2 mt-1",
                        span { class: "text-red-400 text-[10px]", "Failed to send" }
                        button {
                            class: "text-red-400/80 hover:text-red-400 text-[10px] underline",
                            onclick: move |_| {
                                pending_sends.write().dismiss(id);
                            },
                            "Dismiss"
                        }
                    }
                }
            } else {
                // Matches ChatBubbleHuman (is_me) exactly so the SSE swap is
                // seamless; queued only dims and swaps the footer label.
                div {
                    class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tr-sm bg-blue-900/40 border border-blue-800/50 text-xs {bubble_opacity}",
                    style: "border-right: 3px solid {sender_color};",
                    div {
                        class: "text-[10px] font-medium mb-0.5",
                        style: "color: {sender_color};",
                        "{sender_name}"
                    }
                    div { class: "text-gray-200 break-words", "{send.payload}" }
                    // Footer: queued sends show "Sending…" until the turn ends; otherwise the send time matches the finalized entry's footer so the bottom edge doesn't shift on swap.
                    div {
                        class: "text-right mt-1",
                        if queued {
                            span {
                                class: "text-gray-500 text-[10px] italic animate-pulse",
                                "Sending…"
                            }
                        } else {
                            span {
                                class: "text-gray-500 text-[10px]",
                                "{relative_time(js_sys::Date::now() / 1000.0)}"
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod queued_predicate_tests {
    use super::send_is_queued;

    #[test]
    fn queued_only_for_standard_sends_to_an_executing_agent() {
        // (priority, executing) truth table — queued iff standard × executing.
        assert!(send_is_queued(false, true));
        assert!(!send_is_queued(false, false), "idle target sends instantly");
        assert!(
            !send_is_queued(true, true),
            "priority interrupts, not queues"
        );
        assert!(!send_is_queued(true, false));
    }
}

#[cfg(test)]
mod reconcile_count_tests {
    use super::count_user_entries;
    use crate::models::HistoryEntry;

    fn entry(from: &str) -> HistoryEntry {
        HistoryEntry {
            role: "user".to_string(),
            content: serde_json::Value::String("m".to_string()),
            created_at: 100.0,
            seq: Some(1),
            from: Some(from.to_string()),
        }
    }

    #[test]
    fn counts_user_rows_from_the_whole_batch_not_just_the_backfill() {
        // Initial-load regression: the finalized user row REST returned (not the
        // SSE backfill) must still be counted, else its optimistic bubble sticks.
        let batch = vec![
            entry("user:u1:Alice"),
            entry("self"),
            entry("system"),
            entry("user:u2:Bob"),
            entry("agent-xyz:Helper"),
        ];
        assert_eq!(count_user_entries(&batch), 2);
        assert_eq!(count_user_entries(&[]), 0);
        assert_eq!(count_user_entries(&[entry("self")]), 0);
    }
}

#[cfg(test)]
mod reconcile_match_tests {
    use super::{user_row_texts, HistoryEntry};
    use crate::models::PendingSendsState;
    use serde_json::json;

    fn user_entry(body_with_envelope: &str) -> HistoryEntry {
        HistoryEntry {
            role: "user".to_string(),
            content: json!([{ "Text": body_with_envelope }]),
            created_at: 100.0,
            seq: Some(1),
            from: Some("user:u1:Alice".to_string()),
        }
    }

    #[test]
    fn user_row_texts_strips_the_message_envelope() {
        let batch = vec![user_entry(
            "[2026-07-04 10:00:00]\nFrom: Alice (human user)\nType: Standard\n\nhello world",
        )];
        assert_eq!(user_row_texts(&batch), vec!["hello world".to_string()]);
    }

    #[test]
    fn queued_bubble_survives_reopen_when_its_row_is_absent() {
        // Re-open mid-turn: the batch has a prior user row but NOT the still-queued
        // send's row. Content-matching leaves the "Sending…" bubble standing, where
        // a whole-batch count would have wrongly cleared it.
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
        )];
        let texts = user_row_texts(&batch);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued message".into(), false);
        assert_eq!(sends.reconcile_matching("a", &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn delivered_bubble_reconciles_when_its_row_is_present() {
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Priority\n*** PRIORITY MESSAGE ***\n\nhi there",
        )];
        let texts = user_row_texts(&batch);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hi there".into(), true);
        assert_eq!(sends.reconcile_matching("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }
}
