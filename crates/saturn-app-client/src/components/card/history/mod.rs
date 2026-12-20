use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use self::items::{build_display_items, optimistic_sender, SenderInfo};
use self::pending::{partition_pending, split_reconcile_texts, user_row_texts, PendingSendBubble};
use self::render::{expanded_children, HistoryItemRow, StreamingPreview};
use crate::helpers::color::user_color;
use crate::helpers::files::parse_file_refs;
use crate::helpers::history_repair::{use_history_repair, Update};
use crate::helpers::hooks::use_tick;
use crate::helpers::typewriter::{start_typewriter, TypewriterSignals};
use crate::models::{
    history_now_ms, CurrentUserState, FilesState, GraphState, HistoryEntry, HistoryEpoch,
    HistoryMode, HistoryScrollPosition, HistoryScrollState, HistorySnapshot, HistoryStreamState,
    HistorySyncError, PendingSendsState, SimState, StreamingState, ToastState, UiState,
    HISTORY_PAGE_SIZE,
};
use crate::net::api;

mod anchor;
mod items;
mod pending;
mod preview;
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

#[derive(Clone, PartialEq, Default)]
struct AgentView {
    title: String,
    is_fork: bool,
    executing: bool,
    compacting: bool,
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
        crate::render_health::desktop::history(self.entries.len());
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
    history: Signal<HistorySnapshot>,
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
        entries: history.read().entries.clone(),
        names: names(),
        sender: sender(),
    })
}

fn reconnect(previous: HistoryEpoch, next: HistoryEpoch, history: &HistorySnapshot) -> bool {
    previous.session != next.session && previous.revision == next.revision && history.sync.is_some()
}

fn use_display_items(
    inputs: Memo<HistoryInputs>,
    navigation: Signal<u64>,
) -> Memo<Vec<(String, items::DisplayItem)>> {
    use_memo(move || {
        // A cache hit can set loaded in the same render as navigation. Read
        // the new inputs now rather than waiting for chained memo updates.
        let _ = navigation();
        inputs.read().project()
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

    let mut history = use_signal(HistorySnapshot::default);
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
    let streaming = use_context::<Signal<StreamingState>>();
    let connected = use_memo(move || history_stream.read().connected);
    let agent_stream = use_memo(move || {
        streaming
            .read()
            .streams
            .get(&current_agent())
            .map(|t| (t.clone(), t.chars().count()))
    });
    let stream_reasoning =
        use_memo(move || streaming.read().reasoning.get(&current_agent()).cloned());
    let agent_view = use_memo(move || {
        graph
            .read()
            .nodes
            .get(&current_agent())
            .map(|n| AgentView {
                title: n.title.clone(),
                is_fork: n.is_ephemeral(),
                executing: matches!(
                    n.status,
                    crate::models::AgentStatus::Executing
                        | crate::models::AgentStatus::Reconnecting
                ),
                compacting: n.compacting,
            })
            .unwrap_or_default()
    });
    let scroll_id = format!("history-scroll-{}", agent_id);
    let mut toasts = use_context::<Signal<ToastState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    // Two-buffer typewriter: `stream_target` = full SSE text so far,
    // `stream_visible_len` (chars) = what's rendered; `typewriter_anim_id` is
    // the rAF loop's cancellation token.
    let mut stream_target = use_signal(|| Option::<String>::None);
    let mut stream_visible_len = use_signal(|| 0usize);
    let mut stream_target_chars = use_signal(|| 0usize);
    let mut typewriter_anim_id = use_signal(|| Option::<u64>::None);
    let mut preview = use_signal(preview::Preview::default);
    let mut clear_preview = move || {
        stream_target.set(None);
        stream_target_chars.set(0);
        stream_visible_len.set(0);
        typewriter_anim_id.set(None);
    };
    let mut last_pending_count = use_signal(|| 0usize);
    // Expanded entries (tool calls/responses, agent messages).
    let mut expanded_set = use_signal(std::collections::HashSet::<String>::new);

    let repair = use_history_repair();
    let mut repair_error = use_signal(|| None::<HistorySyncError>);
    let mut invalidated_anchor = use_signal(|| None::<anchor::Anchor>);
    let mut restore_anchor = use_signal(|| None::<anchor::Anchor>);
    let tick = use_tick(10_000);

    let mut reset_view_state = move || {
        history.set(HistorySnapshot::default());
        repair_error.set(None);
        invalidated_anchor.set(None);
        restore_anchor.set(None);
        loading.set(false);
        initial_loaded.set(false);
        needs_scroll_bottom.set(false);
        needs_scroll_restore.set(None);
        is_at_bottom.set(true);
        last_pending_count.set(0);
        preview.set(preview::Preview::default());
        clear_preview();
        expanded_set.set(std::collections::HashSet::new());
    };

    // Reset state when agent changes (component is reused, not remounted)
    let viewer = current_user.read().user.as_ref().map(|u| u.id.clone());
    let mut active_viewer = use_signal(|| None);
    let identity = (viewer, repair.enabled());
    let changed =
        *current_agent.read() != agent_id || active_viewer.peek().as_ref() != Some(&identity);
    if changed {
        history_stream.write().sync_user(identity.0.as_deref());
        active_viewer.set(Some(identity));
        current_agent.set(agent_id.clone());
    }
    let epoch = use_memo(move || history_stream.read().epoch(&current_agent()));
    let previous = *view_epoch.peek();
    let opening = changed || epoch() != previous;
    if opening {
        let next = epoch();
        view_epoch.set(next);
        navigation += 1;
        if !changed
            && repair.enabled()
            && *initial_loaded.peek()
            && reconnect(previous, next, &history.peek())
        {
            // Same viewer and conversation. Keep the verified rows during a
            // disconnect but stop trusting the former connection's overlay.
            history.write().retire();
            preview.set(preview::Preview::default());
            clear_preview();
        } else {
            let anchor = if !changed && repair.enabled() {
                invalidated_anchor.peek().clone().or_else(|| {
                    if *is_at_bottom.peek() {
                        None
                    } else {
                        anchor::Anchor::capture(&scroll_id)
                    }
                })
            } else {
                None
            };
            reset_view_state();
            invalidated_anchor.set(anchor);
        }
    }

    let saved = history_scroll.clone();
    let mut publish = move |update| {
        let id = current_agent.peek().clone();
        let (snapshot, live, older) = match update {
            Update::Failed(error) => {
                if error == HistorySyncError::Denied {
                    reset_view_state();
                }
                repair_error.set(Some(error));
                return;
            }
            Update::Live(fresh, snapshot) => (snapshot, fresh, false),
            Update::Synced(mode, snapshot, live) => {
                if repair_error.peek().is_some() {
                    repair_error.set(None);
                }
                (snapshot, live, mode == HistoryMode::Older)
            }
        };
        let first = !*initial_loaded.peek();
        let own = current_user
            .peek()
            .user
            .as_ref()
            .map(|user| user.id.clone());
        if first {
            let lost = history_stream.write().take_lost_fresh(&id);
            let (fresh, stale) =
                split_reconcile_texts(&snapshot.entries, lost.iter().chain(&live), own.as_deref());
            if !fresh.is_empty() || !stale.is_empty() {
                pending_sends.write().reconcile_initial(&id, &fresh, &stale);
            }
        } else if !live.is_empty() {
            let fresh = user_row_texts(&live, own.as_deref());
            if !fresh.is_empty() {
                pending_sends.write().reconcile_fresh(&id, &fresh);
            }
        }
        if !first && *history.peek() == snapshot {
            return;
        }
        // Capture before replacing the rendered rows, not when the request
        // starts. A long read can span both scrolling and live appends.
        if first {
            initial_loaded.set(true);
            if let Some(anchor) = invalidated_anchor.write().take() {
                is_at_bottom.set(false);
                restore_anchor.set(Some(anchor));
            } else if let Some(position) = saved.get(&id) {
                is_at_bottom.set(position.at_bottom);
                needs_scroll_restore.set(Some(position));
            } else {
                needs_scroll_bottom.set(true);
            }
        } else if *is_at_bottom.peek() && !older {
            needs_scroll_bottom.set(true);
        } else if let Some(anchor) = anchor::Anchor::capture(&format!("history-scroll-{id}")) {
            restore_anchor.set(Some(anchor));
        }
        history.set(snapshot);
    };
    let selected = move || {
        let id = current_agent();
        if view_epoch() != history_stream.read().epoch(&id) {
            return (String::new(), 0);
        }
        (id, navigation())
    };
    // Paint the warm snapshot before the repair lane drains any new events.
    // The cache already includes buffered SSE rows: retain their freshness
    // for legacy optimistic bubbles, but let the lane deduplicate by seq.
    if opening
        && repair.enabled()
        && !*initial_loaded.peek()
        && !agent_id.is_empty()
        && !agent_id.starts_with("local-")
    {
        let cached = history_stream
            .write()
            .cache
            .get(&agent_id, history_now_ms());
        if let Some(snapshot) = cached.filter(|s| s.sync.is_some()) {
            let pending = history_stream
                .peek()
                .buffers
                .get(&agent_id)
                .cloned()
                .unwrap_or_default();
            publish(Update::Live(pending, snapshot));
        }
    }
    repair.bind(selected, history, publish, |_| vec![], |_, _| None);

    use_effect(move || {
        let Some(anchor) = restore_anchor() else {
            return;
        };
        restore_anchor.set(None);
        let id = current_agent.peek().clone();
        let generation = *navigation.peek();
        let epoch = *view_epoch.peek();
        crate::helpers::dom::next_frame(move || {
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
            let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(&format!("history-scroll-{id}")))
            else {
                return;
            };
            if !anchor.restore(&el) {
                el.set_scroll_top(el.scroll_height());
                is_at_bottom.set(true);
                toasts.write().push(
                    crate::models::ToastKind::Info,
                    "History changed. Showing latest.",
                );
            }
        });
    });

    // Initial fetch (re-runs when current_agent changes)
    let history_scroll_fetch = history_scroll.clone();
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        let saved_position = history_scroll_fetch.get(&id);
        let epoch = view_epoch();
        let generation = navigation();
        let online = connected();
        let sync = repair.enabled();
        let requests = history_requests.clone();
        async move {
            // Local drafts have no server-side history yet; skip the fetch.
            if sync
                || id.is_empty()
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
            let cached = cached.filter(|snapshot| snapshot.sync.is_none());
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
                    .map(|batch| HistorySnapshot::from_page(batch, batch_size))
            };
            if !history_request_current(
                &id,
                generation,
                epoch,
                current_agent,
                navigation,
                history_stream,
            ) || repair.enabled()
            {
                return;
            }
            match result {
                Ok(mut snapshot) => {
                    if !cache_hit {
                        if let Some(retained) = history_stream
                            .peek()
                            .cache
                            .peek(&id)
                            .filter(|s| s.sync.is_none())
                        {
                            let mut retained = retained.clone();
                            retained.merge_live(snapshot.entries);
                            snapshot = retained;
                        }
                    }
                    // SSE rows that beat their REST persistence merge by seq, in order.
                    let pending = history_stream.write().take(&id);
                    // Rows evicted/invalidated while the card was closed are
                    // fresh evidence too — reconcile-only, never merged.
                    let lost = history_stream.write().take_lost_fresh(&id);
                    let evidence = lost.iter().chain(&pending);
                    let own_id = current_user.peek().user.as_ref().map(|u| u.id.clone());
                    let (fresh_texts, stale_texts) =
                        split_reconcile_texts(&snapshot.entries, evidence, own_id.as_deref());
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
                    history.set(snapshot);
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
            crate::helpers::dom::next_frame(move || {
                scroll_to_bottom(&sid);
            });
        }
    });

    let scroll_id_restore = scroll_id.clone();
    use_effect(move || {
        if let Some(position) = needs_scroll_restore() {
            needs_scroll_restore.set(None);
            let sid = scroll_id_restore.clone();
            crate::helpers::dom::next_frame(move || {
                restore_scroll_position(&sid, position);
            });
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
        let has = history
            .read()
            .entries
            .iter()
            .any(|e| (e.created_at as i64) == tgt_ts_i64);
        if !has {
            // Not in the loaded batch — clear the target and give up for now.
            ui.write().scroll_target = None;
            return;
        }
        let element_id = format!("history-entry-{tgt_ts_i64}");
        crate::helpers::dom::next_frame(move || {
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
        if !repair.enabled() && initial_loaded() && history_stream.read().has_pending(&aid_effect) {
            let pending = history_stream
                .write()
                .take_candidates(&aid_effect, &history.peek().entries);
            if !pending.is_empty() {
                let fresh = history.write().merge_live(pending);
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

                    // Atomic swap: finalized entry replaces the streaming
                    // bubble; clearing `typewriter_anim_id` cancels the rAF loop.
                    clear_preview();
                    if is_at_bottom() {
                        needs_scroll_bottom.set(true);
                    }
                }
            }
        }

        let live = agent_stream();
        if repair.enabled() {
            let fence = history_stream
                .read()
                .assistant_sequence
                .get(&aid_effect)
                .copied()
                .unwrap_or_default();
            let present = history.read().entries.iter().any(|entry| {
                entry.seq == Some(fence) && entry.role.eq_ignore_ascii_case("assistant")
            });
            let action =
                preview
                    .write()
                    .observe(live.as_ref().is_some_and(|(_, n)| *n > 0), fence, present);
            match action {
                preview::Transition::Hold => {}
                preview::Transition::Retire => clear_preview(),
                preview::Transition::Schedule(serial) => {
                    let id = aid_effect.clone();
                    let generation = *navigation.peek();
                    let epoch = *view_epoch.peek();
                    spawn(async move {
                        gloo_timers::future::TimeoutFuture::new(3000).await;
                        if history_request_current(
                            &id,
                            generation,
                            epoch,
                            current_agent,
                            navigation,
                            history_stream,
                        ) && streaming
                            .peek()
                            .streams
                            .get(&id)
                            .is_none_or(String::is_empty)
                            && preview.write().expire(serial)
                        {
                            clear_preview();
                            repair.trigger();
                        }
                    });
                }
            }
        }

        // Stream-shadow: global streaming text → local target; typewriter rAF
        // loop paces `stream_visible_len` toward it (snap mode jumps straight).
        if let Some((t, new_total_chars)) = live {
            let prev_total_chars = *stream_target_chars.peek();
            if new_total_chars != prev_total_chars || stream_target.peek().as_ref() != Some(&t) {
                stream_target.set(Some(t));
                stream_target_chars.set(new_total_chars);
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
                && !loading()
                && !aid2.starts_with("local-")
            {
                let sync = repair.enabled();
                if !can_page(sync, &history.peek()) {
                    return;
                }
                if sync {
                    repair.older();
                    return;
                }
                let id = aid2.clone();
                let sid = scroll_id_scroll.clone();
                let requests = history_requests_page.clone();
                let epoch = view_epoch();
                let generation = navigation();
                let before_seq = history.peek().before_seq();
                crate::render_health::desktop::page();
                let current_offset = history.peek().offset;
                loading.set(true);
                wasm_bindgen_futures::spawn_local(async move {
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
                    ) || repair.enabled()
                    {
                        return;
                    }
                    match result {
                        Ok(batch) => {
                            {
                                let mut fs = files_state.write();
                                for entry in &batch {
                                    for fr in parse_file_refs(entry, &id) {
                                        fs.insert_unique(fr);
                                    }
                                }
                            }
                            {
                                let mut snapshot = history.write();
                                snapshot.prepend_older(batch, bs, current_offset);
                                history_stream.write().cache.admit(
                                    &id,
                                    &snapshot,
                                    history_now_ms(),
                                );
                            }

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

    let history_inputs = use_history_inputs(history, graph, current_user);
    let display_items = use_display_items(history_inputs, navigation);
    let integration_targets = use_memo(move || {
        if history
            .read()
            .entries
            .iter()
            .any(|row| !row.tool_integration_ids().is_empty())
        {
            Some(current_agent())
        } else {
            None
        }
    });
    let integration_lookup =
        crate::components::integrations::embeds::use_embed_lookup(integration_targets);
    // Read at the top level, not inside block-wrapped rsx below, or reactivity
    // tracking silently fails and the "Sending…" bubble only updates on
    // unrelated re-renders.
    let (delivered_sends, queued_sends) =
        partition_pending(pending_sends.read().for_agent(&agent_id));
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
    let stream_reasoning = stream_reasoning();
    let has_stream_text = stream_text.as_ref().is_some_and(|t| !t.is_empty());
    let has_stream_reasoning = stream_reasoning.as_ref().is_some_and(|r| !r.is_empty());

    let t = tick;
    let expanded_rows = expanded_set.read();

    // Resolve current user info for sender attribution on human-sent messages.
    let sender_info = history_inputs.read().sender();

    // Forks reject both /duplicate and /revert; reconnecting is mid-turn.
    let AgentView {
        title: agent_title,
        is_fork: agent_is_fork,
        executing: agent_executing,
        compacting: agent_compacting,
    } = agent_view();

    // Merges consecutive ToolCall + ToolResponse pairs into display items.
    let display_items = display_items.read();
    let display_items = if initial_loaded() {
        display_items.as_slice()
    } else {
        &[]
    };

    // Resolve the same name+color the finalized self-sent entry will use.
    let (optimistic_name, optimistic_color) = optimistic_sender(&sender_info);

    // Always-render + display:none toggle: conditional insert/remove during
    // the data-arrival cascade triggers HierarchyRequestError crashes.
    let sync = repair.enabled();
    let error = repair_error();
    let waiting = sync && !initial_loaded() && error.is_none() && !agent_id.starts_with("local-");
    let show_older = sync && initial_loaded() && can_page(sync, &history.read());
    let initial_loading_display = if waiting || (loading() && !initial_loaded()) {
        ""
    } else {
        "display: none;"
    };
    let more_loading_display = if loading() && initial_loaded() {
        ""
    } else {
        "display: none;"
    };
    let empty_display = if history.read().entries.is_empty()
        && !loading()
        && !waiting
        && error.is_none()
        && !show_older
    {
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

    if error == Some(HistorySyncError::Denied) {
        return rsx! { button { class: "text-xs text-amber py-1", onclick: move |_| repair.retry(), "History unavailable · Retry" } };
    }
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

            if show_older {
                button { class: "text-xs text-gray-400 py-1", onclick: move |_| repair.older(), "Load older messages" }
            }

            for (item_key, item) in display_items.iter() {
                HistoryItemRow {
                    is_expanded: expanded_rows.contains(item_key),
                    child_expanded: expanded_children(item, &expanded_rows),
                    key: "{item_key}",
                    item: item.clone(),
                    integration_lookup,
                    item_key: item_key.clone(),
                    agent_id: agent_id.clone(),
                    agent_is_fork,
                    agent_title: agent_title.clone(),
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
                }
            }

            // Compacting outranks executing; amber matches the node ring.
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
                }
            }
        }

        if error.is_some() {
            button { class: "absolute top-2 left-1/2 -translate-x-1/2 text-xs text-amber bg-gray-800 rounded-full px-3 py-1 z-10", onclick: move |_| repair.retry(), "History unavailable · Retry" }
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

// A projected page may contain no visible rows. Only the raw cursor
// authorizes paging in sync mode, including during an unverified cold open.
fn can_page(sync: bool, snapshot: &HistorySnapshot) -> bool {
    if sync {
        snapshot.older_cursor().is_some()
    } else {
        !snapshot.all_loaded
    }
}

fn is_near_bottom(scroll_top: i32, client_height: i32, scroll_height: i32) -> bool {
    scroll_top + client_height >= scroll_height - 30
}

#[cfg(test)]
mod scroll_tests {
    use super::{can_page, is_near_bottom};

    #[test]
    fn raw_cursor_allows_paging_through_empty_projections_but_not_an_unverified_tail() {
        use crate::models::{HistoryCheckpoint, HistoryMode, HistorySnapshot, HistorySyncResponse};
        let mut snapshot = HistorySnapshot::default();
        assert!(!can_page(true, &snapshot));
        let mut page = HistorySyncResponse {
            mode: HistoryMode::Replace,
            checkpoint: HistoryCheckpoint {
                boot: "boot".into(),
                seq: 495,
            },
            rows: vec![],
            older_cursor: Some(412),
            receipts: Default::default(),
        };
        snapshot.commit(&page, 0);
        assert!(can_page(true, &snapshot));
        page.mode = HistoryMode::Older;
        page.older_cursor = None;
        snapshot.commit(&page, 0);
        assert!(!can_page(true, &snapshot));
        assert!(!can_page(false, &HistorySnapshot::from_page(vec![], 50)));
    }

    #[test]
    fn bottom_follow_threshold_distinguishes_history_from_latest() {
        assert!(!is_near_bottom(400, 500, 1_000));
        assert!(is_near_bottom(470, 500, 1_000));
        assert!(is_near_bottom(500, 500, 1_000));
    }
}

#[cfg(test)]
mod request_freshness_tests {
    use super::*;

    #[test]
    fn reconnect_keeps_only_synced_history_without_a_rewrite() {
        let previous = HistoryEpoch {
            session: 3,
            revision: 1,
        };
        let mut next = previous;
        next.session += 1;
        let mut snapshot = HistorySnapshot::default();
        assert!(!reconnect(previous, next, &snapshot));
        snapshot.sync = Some(Default::default());
        assert!(reconnect(previous, next, &snapshot));
        next.revision += 1;
        assert!(!reconnect(previous, next, &snapshot));
    }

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
        Signal<HistorySnapshot>,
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
            HistorySnapshot::from_page(
                vec![HistoryEntry {
                    integration_ids: Vec::new(),
                    origin: None,
                    msg_type: None,
                    message_id: None,
                    seq: Some(1),
                    role: "Assistant".into(),
                    content: serde_json::json!("hello"),
                    created_at: 1.0,
                    from: None,
                }],
                50,
            )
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
    fn warm_selection_projects_new_rows_in_the_navigation_render() {
        fn selection() -> Element {
            let mut history = use_signal(HistorySnapshot::default);
            let mut generation = use_signal(|| 0);
            let graph = use_signal(GraphState::default);
            let user = use_signal(CurrentUserState::default);
            let inputs = use_history_inputs(history, graph, user);
            let rows = use_display_items(inputs, generation);
            for seq in [1, 2, 1] {
                history.set(HistorySnapshot::from_page(
                    vec![serde_json::from_value(serde_json::json!({
                        "seq":seq,"role":"Assistant","created_at":1.0,"content":"same"
                    }))
                    .unwrap()],
                    50,
                ));
                generation += 1;
                assert!(
                    matches!(&rows.read()[..], [(_, items::DisplayItem::AssistantMsg(row))] if row.seq == Some(seq))
                );
            }
            rsx! {}
        }
        VirtualDom::new(selection).rebuild_in_place();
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
            entries.write().entries[0].content = serde_json::json!("changed");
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
