use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use self::items::{build_display_items, optimistic_sender, SenderInfo};
use self::render::{render_pending_text, HistoryItemRow, StreamingPreview};
use crate::helpers::color::user_color;
use crate::helpers::files::parse_file_refs;
use crate::helpers::format::relative_time;
use crate::helpers::hooks::use_tick;
use crate::helpers::typewriter::{start_typewriter, TypewriterSignals};
use crate::models::{
    history_now_ms, merge_history_entries, CurrentUserState, FilesState, GraphState, HistoryEntry,
    HistoryEpoch, HistoryScrollPosition, HistoryScrollState, HistorySnapshot, HistoryStreamState,
    PendingSend, PendingSendsState, SimState, StreamingState, ToastState, UiState,
    HISTORY_PAGE_SIZE,
};
use crate::net::api;

mod items;
mod render;

fn history_request_current(
    id: &str,
    generation: u64,
    epoch: HistoryEpoch,
    current_agent: Signal<String>,
    navigation: Signal<u64>,
    stream: Signal<HistoryStreamState>,
) -> bool {
    current_agent
        .try_peek()
        .is_ok_and(|current| current.as_str() == id)
        && navigation
            .try_peek()
            .is_ok_and(|current| *current == generation)
        && stream
            .try_peek()
            .is_ok_and(|current| current.epoch(id) == epoch)
}

#[derive(Clone, PartialEq)]
struct HistoryInputs {
    entries: Vec<HistoryEntry>,
    names: std::collections::HashMap<String, String>,
    sender: (String, String, Option<String>),
}

impl HistoryInputs {
    fn sender(&self) -> SenderInfo {
        SenderInfo {
            default_name: self.sender.0.clone(),
            default_color: self.sender.1.clone(),
            current_user_id: self.sender.2.clone(),
        }
    }

    fn project(&self) -> Vec<(String, items::DisplayItem)> {
        let graph = GraphState {
            nodes: self
                .names
                .iter()
                .map(|(id, name)| {
                    (
                        id.clone(),
                        crate::models::AgentNode::new(id.clone(), name.clone(), None, None, None),
                    )
                })
                .collect(),
            ..Default::default()
        };
        build_display_items(&self.entries, &graph, &self.sender())
    }
}

fn use_history_inputs(
    entries: Signal<Vec<HistoryEntry>>,
    graph: Signal<GraphState>,
    user: Signal<CurrentUserState>,
) -> Memo<HistoryInputs> {
    let names = use_memo(move || {
        graph
            .read()
            .nodes
            .iter()
            .map(|(id, node)| (id.clone(), node.title.clone()))
            .collect()
    });
    let sender = use_memo(move || {
        user.read()
            .user
            .as_ref()
            .map(|user| {
                (
                    user.display_name.clone(),
                    user_color(&user.id).to_owned(),
                    Some(user.id.clone()),
                )
            })
            .unwrap_or_else(|| ("User".into(), "#7a92b0".into(), None))
    });
    use_memo(move || HistoryInputs {
        entries: entries(),
        names: names(),
        sender: sender(),
    })
}

#[component]
pub fn HistoryView(agent_id: String) -> Element {
    let sim = use_context::<Signal<SimState>>();
    let graph = use_context::<Signal<GraphState>>();
    let mut files_state = use_context::<Signal<FilesState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let history_scroll = use_context::<HistoryScrollState>();
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();
    let batch_size = sim
        .read()
        .params
        .history_batch_size
        .clamp(1, HISTORY_PAGE_SIZE);
    let history_requests = use_context::<api::HistoryRequests>();
    let history_requests_page = history_requests.clone();

    let mut entries = use_signal(Vec::<HistoryEntry>::new);
    let mut offset = use_signal(|| 0u32);
    let mut all_loaded = use_signal(|| false);
    let mut loading = use_signal(|| false);
    let mut initial_loaded = use_signal(|| false);
    let mut needs_scroll_bottom = use_signal(|| false);
    let mut needs_scroll_restore = use_signal(|| Option::<HistoryScrollPosition>::None);
    let mut history_stream = use_context::<Signal<HistoryStreamState>>();
    let mut is_at_bottom = use_signal(|| true);
    let mut current_agent = use_signal(String::new);
    let mut view_epoch = use_signal(|| HistoryEpoch {
        session: 0,
        revision: 0,
    });
    let mut navigation = use_signal(|| 0u64);
    let connected = use_memo(move || history_stream.read().connected);
    let scroll_id = format!("history-scroll-{}", agent_id);
    let streaming = use_context::<Signal<StreamingState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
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
        needs_scroll_restore.set(None);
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
        navigation += 1;
        view_epoch.set(history_stream.peek().epoch(&agent_id));
    }

    use_effect(move || {
        let epoch = history_stream.read().epoch(&current_agent());
        if epoch != view_epoch() {
            view_epoch.set(epoch);
            navigation += 1;
            reset_view_state();
        }
    });

    // Initial fetch (re-runs when current_agent changes)
    let history_scroll_fetch = history_scroll.clone();
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        let saved_position = history_scroll_fetch.get(&id);
        let epoch = view_epoch();
        let generation = navigation();
        let online = connected();
        let requests = history_requests.clone();
        async move {
            // Local drafts have no server-side history yet; skip the fetch.
            if id.is_empty()
                || id.starts_with("local-")
                || *initial_loaded.peek()
                || !online
                || !history_request_current(
                    &id,
                    generation,
                    epoch,
                    current_agent,
                    navigation,
                    history_stream,
                )
            {
                return;
            }
            loading.set(true);
            let cached = history_stream.write().cache.get(&id, history_now_ms());
            let cache_hit = cached.is_some();
            let result = if let Some(snapshot) = cached {
                Ok(snapshot)
            } else {
                requests
                    .load(api::HistoryRequest {
                        agent_id: id.clone(),
                        epoch,
                        limit: batch_size,
                        offset: 0,
                        before_seq: None,
                    })
                    .await
                    .map(|batch| HistorySnapshot {
                        all_loaded: (batch.len() as u32) < batch_size,
                        offset: batch.len() as u32,
                        entries: batch,
                    })
            };
            if !history_request_current(
                &id,
                generation,
                epoch,
                current_agent,
                navigation,
                history_stream,
            ) {
                return;
            }
            match result {
                Ok(mut snapshot) => {
                    if !cache_hit {
                        if let Some(retained) = history_stream.peek().cache.peek(&id) {
                            let mut retained = retained.clone();
                            retained.merge_live(snapshot.entries);
                            snapshot = retained;
                        }
                    }
                    // Drain SSE entries that arrived while REST was in flight; the seq-aware merge dedups against REST and slots stragglers into insertion order, closing the race where an SSE event outruns its own REST persistence.
                    let pending = history_stream.write().take(&id);
                    // Rows evicted/invalidated while the card was closed are
                    // fresh evidence too — reconcile-only, never merged.
                    let lost = history_stream.write().take_lost_fresh(&id);
                    let evidence: Vec<HistoryEntry> =
                        lost.into_iter().chain(pending.iter().cloned()).collect();
                    let own_id = current_user.peek().user.as_ref().map(|u| u.id.clone());
                    let (fresh_texts, stale_texts) =
                        split_reconcile_texts(&snapshot.entries, &evidence, own_id.as_deref());
                    snapshot.merge_live(pending);
                    if !stale_texts.is_empty() || !fresh_texts.is_empty() {
                        pending_sends
                            .write()
                            .reconcile_initial(&id, &fresh_texts, &stale_texts);
                    }
                    // Populate FilesState from fetched entries; SSE covers live
                    // entries, this covers pre-session history on card open.
                    {
                        let mut fs = files_state.write();
                        for entry in &snapshot.entries {
                            for fr in parse_file_refs(entry, &id) {
                                fs.insert_unique(fr);
                            }
                        }
                    }
                    if !cache_hit {
                        history_stream
                            .write()
                            .cache
                            .admit(&id, &snapshot, history_now_ms());
                    }
                    all_loaded.set(snapshot.all_loaded);
                    offset.set(snapshot.offset);
                    entries.set(snapshot.entries);
                    initial_loaded.set(true);
                    if let Some(position) = saved_position {
                        is_at_bottom.set(position.at_bottom);
                        needs_scroll_restore.set(Some(position));
                    } else {
                        needs_scroll_bottom.set(true);
                    }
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

    let scroll_id_restore = scroll_id.clone();
    use_effect(move || {
        if let Some(position) = needs_scroll_restore() {
            needs_scroll_restore.set(None);
            let sid = scroll_id_restore.clone();
            let cb = Closure::once(move || {
                restore_scroll_position(&sid, position);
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
            let mut pending = history_stream.write().take(&aid_effect);
            if let Some(snapshot) = history_stream.peek().cache.peek(&aid_effect) {
                pending.extend(snapshot.entries.iter().cloned());
            }
            if !pending.is_empty() {
                let mut snapshot = HistorySnapshot {
                    entries: entries.peek().clone(),
                    all_loaded: all_loaded(),
                    offset: offset(),
                };
                let fresh = snapshot.merge_live(pending);
                if !fresh.is_empty() {
                    // Match bubbles to fresh rows by body text: a delivered send's
                    // row can land before an older queued send's, so a count-based
                    // FIFO drop would release the wrong bubble. Server-reframed rows
                    // never text-match; reconcile_fresh releases those by fallback.
                    let own_id = current_user.peek().user.as_ref().map(|u| u.id.clone());
                    let row_texts = user_row_texts(&fresh, own_id.as_deref());
                    if !row_texts.is_empty() {
                        pending_sends
                            .write()
                            .reconcile_fresh(&aid_effect, &row_texts);
                    }

                    entries.set(snapshot.entries);
                    offset.set(snapshot.offset);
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
    let history_scroll_onscroll = history_scroll.clone();
    let onscroll = move |_evt: Event<ScrollData>| {
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        if let Some(el) = document.get_element_by_id(&scroll_id_scroll) {
            let scroll_top = el.scroll_top();
            let client_height = el.client_height();
            let scroll_height = el.scroll_height();
            let at_bottom = is_near_bottom(scroll_top, client_height, scroll_height);
            is_at_bottom.set(at_bottom);
            history_scroll_onscroll.save(
                &aid2,
                HistoryScrollPosition {
                    top: scroll_top,
                    at_bottom,
                },
            );
            if scroll_top < 40
                && initial_loaded()
                && connected()
                && !all_loaded()
                && !loading()
                && !aid2.starts_with("local-")
            {
                let id = aid2.clone();
                let sid = scroll_id_scroll.clone();
                let requests = history_requests_page.clone();
                let epoch = view_epoch();
                let generation = navigation();
                let before_seq = entries.peek().first().and_then(|entry| entry.seq);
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

                    let result = requests
                        .load(api::HistoryRequest {
                            agent_id: id.clone(),
                            epoch,
                            limit: bs,
                            offset: current_offset,
                            before_seq,
                        })
                        .await;
                    if !history_request_current(
                        &id,
                        generation,
                        epoch,
                        current_agent,
                        navigation,
                        history_stream,
                    ) {
                        return;
                    }
                    match result {
                        Ok(batch) => {
                            if (batch.len() as u32) < bs {
                                if let Ok(mut a) = all_loaded.try_write() {
                                    *a = true;
                                }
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
                            let mut combined = batch;
                            if let Ok(mut held) = entries.try_write() {
                                merge_history_entries(&mut combined, held.clone());
                                *held = combined;
                                if let Ok(mut o) = offset.try_write() {
                                    *o = current_offset + new_count;
                                }
                            }
                            let snapshot = HistorySnapshot {
                                entries: entries.peek().clone(),
                                all_loaded: *all_loaded.peek(),
                                offset: *offset.peek(),
                            };
                            history_stream
                                .write()
                                .cache
                                .admit(&id, &snapshot, history_now_ms());

                            // Restore scroll position after prepend
                            gloo_timers::future::TimeoutFuture::new(30).await;
                            if !history_request_current(
                                &id,
                                generation,
                                epoch,
                                current_agent,
                                navigation,
                                history_stream,
                            ) {
                                return;
                            }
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
                    if let Ok(mut l) = loading.try_write() {
                        *l = false;
                    }
                });
            }
        }
    };

    let history_inputs = use_history_inputs(entries, graph, current_user);
    let display_items = use_memo(move || history_inputs.read().project());
    // Read at the top level, not inside block-wrapped rsx below, or reactivity
    // tracking silently fails and the "Sending…" bubble only updates on
    // unrelated re-renders.
    let pending_for_agent: Vec<PendingSend> = pending_sends.read().for_agent(&agent_id);
    let (delivered_sends, queued_sends) = partition_pending(&pending_for_agent);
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
    let sender_info = history_inputs.read().sender();

    // Agent title and status for labeling + executing indicator.
    let agent_node = graph_read.nodes.get(&agent_id);
    let agent_title = agent_node.map(|n| n.title.clone()).unwrap_or_default();
    // Forks reject both /duplicate and /revert — hide those actions there.
    let agent_is_fork = agent_node.is_some_and(|n| n.is_ephemeral());
    // Reconnecting is mid-turn: keep the busy indicator + stop affordance live.
    let agent_executing = agent_node.is_some_and(|n| {
        matches!(
            n.status,
            crate::models::AgentStatus::Executing | crate::models::AgentStatus::Reconnecting
        )
    });
    let agent_compacting = agent_node.is_some_and(|n| n.compacting);

    // Merges consecutive ToolCall + ToolResponse pairs into display items.
    let display_items = display_items.read();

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
    let empty_display = if entries.read().is_empty() && !loading() {
        ""
    } else {
        "display: none;"
    };

    // Reactivity-bound read (drives the conditional render below).
    let show_jump = !is_at_bottom();
    let scroll_id_jump = scroll_id.clone();
    let agent_id_jump = agent_id.clone();
    let history_scroll_jump = history_scroll.clone();
    let on_jump_click = move |_| {
        scroll_to_bottom(&scroll_id_jump);
        is_at_bottom.set(true);
        if let Some(position) = current_scroll_position(&scroll_id_jump) {
            history_scroll_jump.save(&agent_id_jump, position);
        }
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
                    agent_id: agent_id.clone(),
                    agent_is_fork,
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

            // Delivered sends sit above the activity indicator: the turn in
            // flight is the agent's reply to them.
            for send in delivered_sends.iter() {
                PendingSendBubble {
                    key: "pending-{send.id}",
                    send: send.clone(),
                    sender_name: optimistic_name.clone(),
                    sender_color: optimistic_color.clone(),
                    queued: send.queued,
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

            // Queued sends render below the indicator + preview: they wait in
            // the inbox and land after the reply in flight.
            for send in queued_sends.iter() {
                PendingSendBubble {
                    key: "pending-{send.id}",
                    send: send.clone(),
                    sender_name: optimistic_name.clone(),
                    sender_color: optimistic_color.clone(),
                    queued: send.queued,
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

fn restore_scroll_position(id: &str, position: HistoryScrollPosition) {
    if position.at_bottom {
        scroll_to_bottom(id);
        return;
    }
    if let Some(el) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(id))
    {
        el.set_scroll_top(position.top);
    }
}

fn current_scroll_position(id: &str) -> Option<HistoryScrollPosition> {
    let el = web_sys::window()?.document()?.get_element_by_id(id)?;
    let top = el.scroll_top();
    Some(HistoryScrollPosition {
        top,
        at_bottom: is_near_bottom(top, el.client_height(), el.scroll_height()),
    })
}

fn is_near_bottom(scroll_top: i32, client_height: i32, scroll_height: i32) -> bool {
    scroll_top + client_height >= scroll_height - 30
}

/// Envelope-stripped body text of each own-user row, for matching optimistic
/// bubbles to their finalized rows by payload. Match-only passes leave
/// still-queued bubbles standing; fresh passes may fallback-release
/// (`PendingSendsState::reconcile_fresh`).
fn user_row_texts<'a>(
    entries: impl IntoIterator<Item = &'a HistoryEntry>,
    own_id: Option<&str>,
) -> Vec<String> {
    entries
        .into_iter()
        .filter(|e| {
            e.from
                .as_deref()
                .is_some_and(|f| is_own_user_row(f, own_id))
        })
        // Text-less user rows (attachment-only) yield "" so a fresh one still
        // counts as a leftover and fallback-releases its bubble.
        .map(|e| user_row_body(&e.content).unwrap_or_default())
        .collect()
}

/// Reconcile evidence must be authored by this client's user: another user's
/// row never matches our bubbles, so as a leftover it would fallback-release
/// one wrongly. Bare "user" rows and an unknown own id stay permissive
/// (bootstrap window; single-player histories).
fn is_own_user_row(from: &str, own_id: Option<&str>) -> bool {
    let Some(id) = own_id else {
        return from.starts_with("user");
    };
    from == "user"
        || from
            .strip_prefix("user:")
            .and_then(|rest| rest.strip_prefix(id))
            .is_some_and(|rest| rest.starts_with(':'))
}

/// Card-open reconcile inputs: drained SSE rows (seq-deduped) are fresh and
/// may fallback-release bubbles; REST copies of rows the drain also returned
/// drop out (by seq, or struct equality for legacy seq-less rows) so one
/// physical row can't consume two bubbles — the rest are match-only.
fn split_reconcile_texts(
    batch: &[HistoryEntry],
    pending: &[HistoryEntry],
    own_id: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<&HistoryEntry> = pending
        .iter()
        .filter(|e| e.seq.is_none_or(|s| seen.insert(s)))
        .collect();
    // Each legacy drained row knocks out at most one equal REST copy.
    let mut legacy: Vec<&HistoryEntry> = deduped
        .iter()
        .copied()
        .filter(|e| e.seq.is_none())
        .collect();
    let stale_texts = user_row_texts(
        batch.iter().filter(|e| match e.seq {
            Some(s) => !seen.contains(&s),
            None => match legacy.iter().position(|p| *p == *e) {
                Some(i) => {
                    legacy.remove(i);
                    false
                }
                None => true,
            },
        }),
        own_id,
    );
    let fresh_texts = user_row_texts(deduped, own_id);
    (fresh_texts, stale_texts)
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

/// Split pending sends into (delivered, queued), each in send order. Delivered
/// bubbles render above the activity indicator, queued ones below it.
fn partition_pending(sends: &[PendingSend]) -> (Vec<PendingSend>, Vec<PendingSend>) {
    sends.iter().cloned().partition(|s| !s.queued)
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
        div {
            class: "flex justify-end",
            if send.failed {
                div {
                    class: "max-w-[85%] px-3 py-2 rounded-2xl rounded-tr-sm bg-red-900/20 border border-red-900/40 text-xs",
                    div { class: "text-gray-200 break-words", {render_pending_text(&send.payload, &send.attachments)} }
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
                    div { class: "text-gray-200 break-words", {render_pending_text(&send.payload, &send.attachments)} }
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
        // Reserved action-row height (h-4) keeps every pending bubble the same
        // height as a finalized row, so replacement/removal never shifts the list.
        div { class: "h-4" }
        }
    }
}

#[cfg(test)]
mod scroll_tests {
    use super::is_near_bottom;

    #[test]
    fn bottom_follow_threshold_distinguishes_history_from_latest() {
        assert!(!is_near_bottom(400, 500, 1_000));
        assert!(is_near_bottom(470, 500, 1_000));
        assert!(is_near_bottom(500, 500, 1_000));
    }
}

#[cfg(test)]
mod pending_bubble_tests {
    use super::*;
    use crate::models::PendingSendsState;

    // Pins the reserved h-4 spacer under optimistic bubbles: finalized rows
    // carry an action row of that height, so without it the swap shifts 16px.
    // Queued branch only — the delivered footer calls js_sys::Date off-wasm.
    #[test]
    fn pending_bubble_reserves_action_row_height() {
        #[component]
        fn Root() -> Element {
            use_context_provider(|| Signal::new(PendingSendsState::default()));
            rsx! {
                PendingSendBubble {
                    send: PendingSend {
                        id: 1,
                        agent_id: "a".to_string(),
                        payload: "hi".to_string(),
                        priority: false,
                        failed: false,
                        queued: true,
                        attachments: Vec::new(),
                    },
                    sender_name: "Me".to_string(),
                    sender_color: "#fff".to_string(),
                    queued: true,
                }
            }
        }
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("class=\"h-4\""), "{html}");
    }
}

#[cfg(test)]
mod pending_partition_tests {
    use super::partition_pending;
    use crate::models::PendingSend;

    fn send(id: u64, queued: bool) -> PendingSend {
        PendingSend {
            id,
            agent_id: "a".to_string(),
            payload: "p".to_string(),
            priority: false,
            failed: false,
            queued,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn partition_splits_on_stored_queued_flag_preserving_send_order() {
        let sends = vec![send(0, false), send(1, true), send(2, false), send(3, true)];
        let (delivered, queued) = partition_pending(&sends);
        let ids = |v: &[PendingSend]| v.iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(&delivered), vec![0, 2]);
        assert_eq!(ids(&queued), vec![1, 3]);
        assert_eq!(partition_pending(&[]), (vec![], vec![]));
    }
}

#[cfg(test)]
mod reconcile_match_tests {
    use super::{split_reconcile_texts, user_row_texts, HistoryEntry};
    use crate::models::{HistoryStreamState, PendingSendsState};
    use serde_json::json;

    // Matches user_entry's `from: user:u1:Alice`.
    const OWN: Option<&str> = Some("u1");

    fn user_entry(body_with_envelope: &str) -> HistoryEntry {
        HistoryEntry {
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!([{ "Text": body_with_envelope }]),
            created_at: 100.0,
            seq: Some(1),
            from: Some("user:u1:Alice".to_string()),
        }
    }

    fn user_entry_seq(body: &str, seq: i64) -> HistoryEntry {
        HistoryEntry {
            origin: None,
            msg_type: None,
            seq: Some(seq),
            ..user_entry(body)
        }
    }

    #[test]
    fn user_row_texts_strips_the_message_envelope() {
        let batch = vec![user_entry(
            "[2026-07-04 10:00:00]\nFrom: Alice (human user)\nType: Standard\n\nhello world",
        )];
        assert_eq!(user_row_texts(&batch, OWN), vec!["hello world".to_string()]);
    }

    #[test]
    fn foreign_user_rows_are_not_reconcile_evidence() {
        let batch = vec![
            user_entry("[t]\nFrom: Alice (human user)\nType: Standard\n\nmine"),
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user:u2:Bob".to_string()),
                ..user_entry("[t]\nFrom: Bob (human user)\nType: Standard\n\ntheirs")
            },
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user".to_string()),
                ..user_entry("[t]\nFrom: ? (human user)\nType: Standard\n\nlegacy")
            },
            // Prefix-colliding id (u1 vs u12) must not match.
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("user:u12:Eve".to_string()),
                ..user_entry("[t]\nFrom: Eve (human user)\nType: Standard\n\ncollide")
            },
        ];
        assert_eq!(
            user_row_texts(&batch, OWN),
            vec!["mine".to_string(), "legacy".to_string()]
        );
        // Unknown identity stays permissive (bootstrap window, single-player).
        assert_eq!(user_row_texts(&batch, None).len(), 4);
    }

    #[test]
    fn foreign_fresh_row_does_not_fallback_release_own_bubble() {
        // Another user's message to the same agent never text-matches ours; as
        // a leftover it would wrongly fallback-release our delivered bubble.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "my pending".into(), true, false);
        let fresh = vec![HistoryEntry {
            origin: None,
            msg_type: None,
            from: Some("user:u2:Bob".to_string()),
            ..user_entry("[t]\nFrom: Bob (human user)\nType: Standard\n\nsomething else")
        }];
        let texts = user_row_texts(&fresh, OWN);
        assert!(texts.is_empty());
        assert_eq!(sends.reconcile_fresh("a", &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn queued_bubble_survives_reopen_when_its_row_is_absent() {
        // Re-open mid-turn: the batch has a prior user row but NOT the still-queued
        // send's row. Content-matching leaves the "Sending…" bubble standing, where
        // a whole-batch count would have wrongly cleared it.
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
        )];
        let texts = user_row_texts(&batch, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued message".into(), false, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 0);
        assert_eq!(sends.for_agent("a").len(), 1);
    }

    #[test]
    fn drain_releases_the_delivered_bubble_not_the_older_queued_one() {
        // SSE drain regression: a priority send lands its row mid-turn while an
        // older queued send is still in the inbox. Text matching must release
        // the delivered bubble; count-based FIFO dropped the queued one.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "queued first".into(), false, true);
        sends.push("a".into(), "delivered second".into(), true, false);
        let fresh = vec![
            user_entry(
                "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\ndelivered second",
            ),
            HistoryEntry {
                origin: None,
                msg_type: None,
                from: Some("self".to_string()),
                ..user_entry("not a user row")
            },
        ];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(texts.len(), 1, "non-user rows don't release bubbles");
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].payload, "queued first");
        assert!(left[0].queued, "the still-queued bubble keeps Sending…");
    }

    #[test]
    fn drain_releases_attachment_marker_bubble_via_fallback() {
        // The runtime splits marker-bearing text into parts with the markers
        // removed, so the finalized row's first text part is only the
        // pre-marker prefix — the drain's fallback releases the bubble.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "see [attachment:1] please".into(), true, false);
        let fresh = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nsee",
        )];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn drain_releases_masked_credential_bubble_via_fallback() {
        // Credential rows are redacted + Q/A-framed server-side and never
        // equal the masked bubble; the drain must still reconcile it.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let fresh = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
        )];
        let texts = user_row_texts(&fresh, OWN);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn reopen_releases_reframed_answer_row_drained_while_card_closed() {
        // Card-closed answer: on reopen the reframed row comes out of the SSE
        // buffer (fresh) amid old REST rows (stale). reconcile_initial must
        // release the masked bubble; a match-only pass would ghost it forever.
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        let rest_batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
        )];
        let drained = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
        )];
        let stale = user_row_texts(&rest_batch, OWN);
        let fresh = user_row_texts(&drained, OWN);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn split_partitions_rest_rows_stale_and_drained_rows_fresh() {
        let batch = vec![user_entry_seq("old row", 1)];
        let pending = vec![user_entry_seq("new row", 2)];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["new row".to_string()]);
        assert_eq!(stale, vec!["old row".to_string()]);
    }

    #[test]
    fn split_drops_rest_copy_of_a_row_the_drain_also_returned() {
        // REST already holds the drained row (same seq): only the fresh copy
        // survives, so one physical row can't consume two identical bubbles.
        let batch = vec![user_entry_seq("hello", 5), user_entry_seq("old", 1)];
        let pending = vec![user_entry_seq("hello", 5)];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["hello".to_string()]);
        assert_eq!(stale, vec!["old".to_string()]);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        let left = sends.for_agent("a");
        assert_eq!(left.len(), 1);
        assert!(left[0].queued, "the still-queued duplicate survives");
    }

    #[test]
    fn split_dedups_same_seq_duplicates_within_the_drain() {
        // Double-emitted SSE row: one fresh copy, so a replay can't trigger an
        // extra fallback release of an unrelated bubble.
        let pending = vec![user_entry_seq("hi", 7), user_entry_seq("hi", 7)];
        let (fresh, stale) = split_reconcile_texts(&[], &pending, OWN);
        assert_eq!(fresh, vec!["hi".to_string()]);
        assert!(stale.is_empty());
    }

    #[test]
    fn split_keeps_distinct_none_seq_rows_on_both_sides() {
        // None-seq drained duplicates (older runtimes) have no identity to
        // dedup on: both stay fresh; a non-equal REST row stays stale.
        let batch = vec![HistoryEntry {
            origin: None,
            msg_type: None,
            seq: None,
            ..user_entry("old")
        }];
        let pending = vec![
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("new")
            },
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("new")
            },
        ];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["new".to_string(), "new".to_string()]);
        assert_eq!(stale, vec!["old".to_string()]);
    }

    #[test]
    fn split_drops_rest_copy_of_a_legacy_row_the_drain_also_returned() {
        // Legacy seq-less runtime: the same physical row in REST and the drain
        // must yield one fresh text — one row consumed by equality per drained
        // copy, so identical bubbles can't be double-consumed.
        let row = HistoryEntry {
            origin: None,
            msg_type: None,
            seq: None,
            ..user_entry("hello")
        };
        let batch = vec![
            row.clone(),
            row.clone(),
            HistoryEntry {
                origin: None,
                msg_type: None,
                seq: None,
                ..user_entry("old")
            },
        ];
        let pending = vec![row.clone()];
        let (fresh, stale) = split_reconcile_texts(&batch, &pending, OWN);
        assert_eq!(fresh, vec!["hello".to_string()]);
        assert_eq!(
            stale,
            vec!["hello".to_string(), "old".to_string()],
            "only one REST copy is knocked out per drained row"
        );
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hello".into(), true, false);
        sends.push("a".into(), "hello".into(), false, true);
        assert_eq!(
            sends.reconcile_initial("a", &fresh, &["old".to_string()]),
            1
        );
        assert!(
            sends.for_agent("a")[0].queued,
            "the still-queued duplicate bubble survives"
        );
    }

    #[test]
    fn reopen_releases_reframed_bubble_invalidated_while_card_closed() {
        // Compaction with the card closed clears the SSE buffer; the reframed
        // row's fresh evidence must survive via lost_fresh or the masked
        // bubble ghosts forever (not failed, so no Dismiss).
        let mut stream = HistoryStreamState::default();
        stream.push(
            "a".into(),
            user_entry_seq(
                "[t]\nFrom: Alice (human user)\nType: Standard\n*** PRIORITY MESSAGE ***\n\nQuestion: token?\n\nAnswer: [credential provided]",
                42,
            ),
        );
        stream.invalidate("a");
        let pending = stream.take("a");
        assert!(pending.is_empty(), "invalidation cleared the buffer");
        let evidence: Vec<HistoryEntry> = stream
            .take_lost_fresh("a")
            .into_iter()
            .chain(pending)
            .collect();
        // Post-compaction REST no longer contains the reframed row.
        let batch = vec![user_entry_seq(
            "[t]\nFrom: Alice (human user)\nType: Standard\n\nearlier message",
            50,
        )];
        let (fresh, stale) = split_reconcile_texts(&batch, &evidence, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "\u{1F512} \u{2022}\u{2022}".into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &fresh, &stale), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn user_row_without_text_part_still_counts_and_reconciles() {
        // Attachment-only rows have no text part; they must still count as a
        // fresh row so their bubble releases instead of ghosting.
        let entry = HistoryEntry {
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: json!([{ "Binary": { "filename": "shot.png" } }]),
            created_at: 100.0,
            seq: Some(9),
            from: Some("user:u1:Alice".to_string()),
        };
        let texts = user_row_texts(&[entry], OWN);
        assert_eq!(texts, vec![String::new()]);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "[attachment:1]".into(), true, false);
        assert_eq!(sends.reconcile_fresh("a", &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }

    #[test]
    fn delivered_bubble_reconciles_when_its_row_is_present() {
        // Legacy envelope shape (pre-urgency `Type: Priority`) — old history
        // rows persist it, so reconcile must stay shape-agnostic.
        let batch = vec![user_entry(
            "[t]\nFrom: Alice (human user)\nType: Priority\n*** PRIORITY MESSAGE ***\n\nhi there",
        )];
        let texts = user_row_texts(&batch, OWN);
        let mut sends = PendingSendsState::default();
        sends.push("a".into(), "hi there".into(), true, false);
        assert_eq!(sends.reconcile_initial("a", &[], &texts), 1);
        assert!(sends.for_agent("a").is_empty());
    }
}

#[cfg(test)]
mod request_freshness_tests {
    use super::*;

    #[test]
    fn replies_cannot_cross_navigation_rewrite_session_or_dropped_view() {
        let dom = VirtualDom::new(|| rsx! {});
        let (mut agent, mut navigation, mut stream) = dom.in_runtime(|| {
            (
                Signal::new_in_scope("a".to_string(), ScopeId::ROOT),
                Signal::new_in_scope(1u64, ScopeId::ROOT),
                Signal::new_in_scope(HistoryStreamState::default(), ScopeId::ROOT),
            )
        });
        let epoch = dom.in_runtime(|| stream.peek().epoch("a"));
        dom.in_runtime(|| {
            assert!(history_request_current(
                "a", 1, epoch, agent, navigation, stream
            ));
            agent.set("b".into());
            assert!(!history_request_current(
                "a", 1, epoch, agent, navigation, stream
            ));
            agent.set("a".into());
            navigation += 1;
            assert!(!history_request_current(
                "a", 1, epoch, agent, navigation, stream
            ));
            stream.write().invalidate("a");
            assert!(!history_request_current(
                "a", 2, epoch, agent, navigation, stream
            ));
            let epoch = stream.peek().epoch("a");
            stream.write().set_connected(true);
            assert!(!history_request_current(
                "a", 2, epoch, agent, navigation, stream
            ));
        });
        drop(dom);
        assert!(!history_request_current(
            "a", 2, epoch, agent, navigation, stream
        ));
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    type Inputs = (
        Signal<Vec<HistoryEntry>>,
        Signal<GraphState>,
        Signal<CurrentUserState>,
        Signal<usize>,
    );
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static PROJECTS: Cell<usize> = const { Cell::new(0) };
    }

    fn root() -> Element {
        let entries = use_signal(|| {
            vec![HistoryEntry {
                origin: None,
                msg_type: None,
                message_id: None,
                seq: Some(1),
                role: "Assistant".into(),
                content: serde_json::json!("hello"),
                created_at: 1.0,
                from: None,
            }]
        });
        let graph = use_signal(|| GraphState {
            nodes: [(
                "a".into(),
                crate::models::AgentNode::new("a".into(), "A".into(), None, None, None),
            )]
            .into(),
            ..Default::default()
        });
        let user = use_signal(CurrentUserState::default);
        let visible = use_signal(|| 0usize);
        INPUTS.with(|slot| *slot.borrow_mut() = Some((entries, graph, user, visible)));
        let inputs = use_history_inputs(entries, graph, user);
        let items = use_memo(move || {
            PROJECTS.with(|count| count.set(count.get() + 1));
            inputs.read().project()
        });
        let _ = items();
        let _ = visible();
        rsx! {}
    }

    #[test]
    fn typewriter_frames_skip_legacy_projection_and_real_inputs_recompute() {
        PROJECTS.with(|count| count.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        for _ in 0..4 {
            dom.in_runtime(|| {
                let (_, mut graph, _, mut visible) = INPUTS.with(|slot| slot.borrow().unwrap());
                visible += 1;
                graph.write().nodes.get_mut("a").unwrap().inbox_count += 1;
            });
            dom.render_immediate(&mut NoOpMutations);
        }
        assert_eq!(PROJECTS.with(Cell::get), 1);
        dom.in_runtime(|| {
            let (_, mut graph, _, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            graph.write().nodes.get_mut("a").unwrap().title = "Renamed".into();
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 2);
        dom.in_runtime(|| {
            let (mut entries, _, _, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            entries.write()[0].content = serde_json::json!("changed");
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 3);
        dom.in_runtime(|| {
            let (_, _, mut user, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            user.write().user = Some(crate::models::User {
                id: "u".into(),
                display_name: "User".into(),
                ..Default::default()
            });
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 4);
    }
}
