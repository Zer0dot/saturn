use dioxus::prelude::*;
use saturn_app_client::dom::{element, on_next_frame};

use self::items::{build_display_items, optimistic_sender, SenderInfo};
use self::pending::{partition_pending, split_reconcile_texts, user_row_texts, PendingSendBubble};
use self::render::{expanded_children, HistoryItemRow, StreamingPreview};
use crate::helpers::color::user_color;
use crate::helpers::history_repair::{use_history_repair, Update};
use crate::helpers::hooks::use_tick;
use crate::helpers::typewriter::{start_typewriter, TypewriterSignals};
use crate::models::{
    history_now_ms, CurrentUserState, GraphState, HistoryEntry, HistoryEpoch, HistoryMode,
    HistoryScrollPosition, HistoryScrollState, HistorySnapshot, HistoryStreamState,
    HistorySyncError, PendingSendsState, StreamingState, ToastState, UiState,
};

mod anchor;
mod items;
mod pending;
mod preview;
mod render;

/// The open view a request was issued for.
struct Ticket {
    id: String,
    generation: u64,
    epoch: HistoryEpoch,
}

/// Signals that decide whether a late reply still belongs to the open view.
#[derive(Clone, Copy)]
struct ViewSignals {
    agent: Signal<String>,
    navigation: Signal<u64>,
    epoch: Signal<HistoryEpoch>,
    stream: Signal<HistoryStreamState>,
}

impl ViewSignals {
    fn ticket(self, id: String) -> Ticket {
        Ticket {
            id,
            generation: *self.navigation.peek(),
            epoch: *self.epoch.peek(),
        }
    }

    /// False once the agent, navigation or epoch moved on, or the view dropped.
    fn is_current(self, ticket: &Ticket) -> bool {
        let id = ticket.id.as_str();
        self.agent.try_peek().is_ok_and(|agent| *agent == id)
            && self
                .navigation
                .try_peek()
                .is_ok_and(|generation| *generation == ticket.generation)
            && self
                .stream
                .try_peek()
                .is_ok_and(|stream| stream.epoch(id) == ticket.epoch)
    }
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
    titles: items::Titles,
    sender: SenderInfo,
}

impl HistoryInputs {
    fn project(&self) -> Vec<(String, items::DisplayItem)> {
        crate::render_health::desktop::history(self.entries.len());
        build_display_items(&self.entries, &self.titles, &self.sender)
    }
}

fn use_history_inputs(
    history: Signal<HistorySnapshot>,
    graph: Signal<GraphState>,
    user: Signal<CurrentUserState>,
) -> Memo<HistoryInputs> {
    let titles = use_memo(move || {
        graph
            .read()
            .nodes
            .iter()
            .map(|(id, node)| (id.clone(), node.title.clone()))
            .collect()
    });
    let sender = use_memo(move || {
        let user = user.read();
        let user = user.user.as_ref();
        SenderInfo {
            default_name: user.map_or_else(|| "User".into(), |u| u.display_name.clone()),
            default_color: user.map_or("#7a92b0", |u| user_color(&u.id)).to_owned(),
            current_user_id: user.map(|u| u.id.clone()),
        }
    });
    use_memo(move || HistoryInputs {
        entries: history.read().entries.clone(),
        titles: titles(),
        sender: sender(),
    })
}

/// The agent's live text, its char count, and the leading chars that came as a
/// snapshot.
fn live_text(streaming: &StreamingState, agent_id: &str) -> Option<(String, usize, usize)> {
    let text = streaming.streams.get(agent_id)?;
    let caught_up = streaming.caught_up.get(agent_id).copied();
    let caught_up = text[..caught_up.unwrap_or_default()].chars().count();
    Some((text.clone(), text.chars().count(), caught_up))
}

/// Leading live chars to show without typing them out. Those written before
/// this window subscribed are never retyped.
fn untyped(visible: usize, total: usize, caught_up: usize, typewriter: bool) -> usize {
    if typewriter {
        visible.max(caught_up)
    } else {
        total
    }
}

fn reconnect(previous: HistoryEpoch, next: HistoryEpoch, loaded: bool) -> bool {
    loaded && previous.session != next.session && previous.revision == next.revision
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
    let graph = use_context::<Signal<GraphState>>();
    let mut ui = use_context::<Signal<UiState>>();
    let history_scroll = use_context::<HistoryScrollState>();
    let mut pending_sends = use_context::<Signal<PendingSendsState>>();

    let mut history = use_signal(HistorySnapshot::default);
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
    let view = ViewSignals {
        agent: current_agent,
        navigation,
        epoch: view_epoch,
        stream: history_stream,
    };
    let streaming = use_context::<Signal<StreamingState>>();
    let connected = use_memo(move || history_stream.read().connected);
    let agent_stream = use_memo(move || live_text(&streaming.read(), &current_agent()));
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
    let viewer = current_user.read().id();
    let mut active_viewer = use_signal(|| None);
    let changed =
        *current_agent.read() != agent_id || active_viewer.peek().as_ref() != Some(&viewer);
    if changed {
        history_stream.write().sync_user(viewer.as_deref());
        active_viewer.set(Some(viewer));
        current_agent.set(agent_id.clone());
    }
    let epoch = use_memo(move || history_stream.read().epoch(&current_agent()));
    let previous = *view_epoch.peek();
    let opening = changed || epoch() != previous;
    if opening {
        let next = epoch();
        view_epoch.set(next);
        navigation += 1;
        if !changed && reconnect(previous, next, *initial_loaded.peek()) {
            // Same viewer and conversation. Keep the verified rows during a
            // disconnect but stop trusting the former connection's overlay.
            history.write().retire();
            preview.set(preview::Preview::default());
            clear_preview();
        } else {
            let anchor = if !changed {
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
        let own = current_user.peek().id();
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
    if opening && !*initial_loaded.peek() && !agent_id.is_empty() && !agent_id.starts_with("local-")
    {
        let cached = history_stream
            .write()
            .cache
            .get(&agent_id, history_now_ms());
        if let Some(snapshot) = cached {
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
        let ticket = view.ticket(current_agent.peek().clone());
        on_next_frame(move || {
            if !view.is_current(&ticket) {
                return;
            }
            let Some(el) = element::<web_sys::Element>(&format!("history-scroll-{}", ticket.id))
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

    // use_effect fires before browser layout, so scrollHeight isn't accurate
    // yet; rAF defers the scroll until after layout/paint.
    let scroll_id_effect = scroll_id.clone();
    use_effect(move || {
        if needs_scroll_bottom() {
            needs_scroll_bottom.set(false);
            let sid = scroll_id_effect.clone();
            on_next_frame(move || {
                scroll_to_bottom(&sid);
            });
        }
    });

    let scroll_id_restore = scroll_id.clone();
    use_effect(move || {
        if let Some(position) = needs_scroll_restore() {
            needs_scroll_restore.set(None);
            let sid = scroll_id_restore.clone();
            on_next_frame(move || {
                restore_scroll_position(&sid, position);
            });
        }
    });

    // Scroll-to-entry request (e.g. from the Files panel) via the entry's
    // `history-entry-{ts}` DOM id; cleared once handled or not loaded.
    let aid_scroll_target = agent_id.clone();
    use_effect(move || {
        let target = ui.read().scroll_target.clone();
        let Some((tgt_agent, tgt_ts)) = target else {
            return;
        };
        if tgt_agent != aid_scroll_target || !initial_loaded() {
            return;
        }
        let ts = tgt_ts as i64;
        let loaded = history
            .read()
            .entries
            .iter()
            .any(|e| e.created_at as i64 == ts);
        if loaded {
            on_next_frame(move || {
                if let Some(el) = element::<web_sys::Element>(&format!("history-entry-{ts}")) {
                    // Bottom-align: the attachment marker sits at the bubble's end.
                    el.scroll_into_view_with_bool(false);
                }
            });
        }
        ui.write().scroll_target = None;
    });

    // Preview/stream/scroll share one effect (each branch no-ops if its input
    // is unchanged).
    let aid_effect = agent_id.clone();
    use_effect(move || {
        let live = agent_stream();
        let fence = history_stream
            .read()
            .assistant_sequence
            .get(&aid_effect)
            .copied()
            .unwrap_or_default();
        let present =
            history.read().entries.iter().any(|entry| {
                entry.seq == Some(fence) && entry.role.eq_ignore_ascii_case("assistant")
            });
        let action = preview.write().observe(
            live.as_ref().is_some_and(|(_, n, _)| *n > 0),
            fence,
            present,
        );
        match action {
            preview::Transition::Hold => {}
            preview::Transition::Retire => clear_preview(),
            preview::Transition::Schedule(serial) => {
                let ticket = view.ticket(aid_effect.clone());
                spawn(async move {
                    gloo_timers::future::TimeoutFuture::new(3000).await;
                    if view.is_current(&ticket)
                        && streaming
                            .peek()
                            .streams
                            .get(&ticket.id)
                            .is_none_or(String::is_empty)
                        && preview.write().expire(serial)
                    {
                        clear_preview();
                        repair.trigger();
                    }
                });
            }
        }

        // Stream-shadow: global streaming text → local target; typewriter rAF
        // loop paces `stream_visible_len` toward it (snap mode jumps straight).
        if let Some((t, new_total_chars, caught_up)) = live {
            let prev_total_chars = *stream_target_chars.peek();
            if new_total_chars != prev_total_chars || stream_target.peek().as_ref() != Some(&t) {
                stream_target.set(Some(t));
                stream_target_chars.set(new_total_chars);
                let enabled = ui.read().typewriter_enabled;
                let visible = *stream_visible_len.peek();
                let shown = untyped(visible, new_total_chars, caught_up, enabled);
                if shown != visible {
                    stream_visible_len.set(shown);
                }
                if shown > visible && is_at_bottom() {
                    needs_scroll_bottom.set(true);
                }
                if enabled && typewriter_anim_id.read().is_none() {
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
        let Some(el) = element::<web_sys::Element>(&scroll_id_scroll) else {
            return;
        };
        let scroll_top = el.scroll_top();
        let at_bottom = is_near_bottom(scroll_top, el.client_height(), el.scroll_height());
        // Skip no-op writes: each one re-runs HistoryView and its scroll effect.
        if *is_at_bottom.peek() != at_bottom {
            is_at_bottom.set(at_bottom);
        }
        history_scroll_onscroll.save(
            &aid2,
            HistoryScrollPosition {
                top: scroll_top,
                at_bottom,
            },
        );
        if scroll_top >= 40
            || !initial_loaded()
            || !connected()
            || aid2.starts_with("local-")
            || history.peek().older_cursor().is_none()
        {
            return;
        }
        repair.older();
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
    let t = tick;
    let expanded_rows = expanded_set.read();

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

    let (optimistic_name, optimistic_color) = optimistic_sender(&history_inputs.read().sender);

    // Always-render + display:none toggle: conditional insert/remove during
    // the data-arrival cascade triggers HierarchyRequestError crashes.
    let error = repair_error();
    let waiting = !initial_loaded() && error.is_none() && !agent_id.starts_with("local-");
    // A projected page may contain no visible rows; only the cursor allows paging.
    let show_older = initial_loaded() && history.read().older_cursor().is_some();
    let initial_loading_display = if waiting { "" } else { "display: none;" };
    let empty_display =
        if history.read().entries.is_empty() && !waiting && error.is_none() && !show_older {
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

            StreamTail {
                compacting: agent_compacting,
                executing: agent_executing,
                target: stream_target,
                visible_len: stream_visible_len,
                reasoning: stream_reasoning,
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

/// Activity indicator and live stream preview. Owns the per-frame typewriter
/// reads so a frame re-renders only this tail, not every history row.
#[component]
fn StreamTail(
    compacting: bool,
    executing: bool,
    target: Signal<Option<String>>,
    visible_len: Signal<usize>,
    reasoning: Memo<Option<String>>,
) -> Element {
    // `char_indices().nth(n)` gives a UTF-8-safe byte boundary at char `n`.
    let text = target.read().as_ref().map(|t| {
        let cut = t
            .char_indices()
            .nth(visible_len())
            .map_or(t.len(), |(i, _)| i);
        t[..cut].to_string()
    });
    // Live reasoning shows raw (no typewriter) until the turn finalizes.
    let reasoning = reasoning();
    let has_text = text.as_ref().is_some_and(|t| !t.is_empty());
    let has_reasoning = reasoning.as_ref().is_some_and(|r| !r.is_empty());
    rsx! {
        // Compacting outranks executing; amber matches the node ring.
        if compacting {
            div {
                class: "flex justify-start",
                div {
                    class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                    span { class: "text-amber animate-pulse", "●" }
                    "Compacting conversation…"
                }
            }
        } else if executing && !has_text && !has_reasoning {
            div {
                class: "flex justify-start",
                div {
                    class: "px-3 py-2 text-xs text-gray-400 italic flex items-center gap-2",
                    span { class: "text-sky animate-pulse", "●" }
                    "Processing…"
                }
            }
        }
        if has_text || has_reasoning {
            StreamingPreview { text: text.unwrap_or_default(), reasoning }
        }
    }
}

fn scroll_to_bottom(id: &str) {
    if let Some(el) = element::<web_sys::Element>(id) {
        el.set_scroll_top(el.scroll_height());
    }
}

fn restore_scroll_position(id: &str, position: HistoryScrollPosition) {
    if position.at_bottom {
        scroll_to_bottom(id);
    } else if let Some(el) = element::<web_sys::Element>(id) {
        el.set_scroll_top(position.top);
    }
}

fn current_scroll_position(id: &str) -> Option<HistoryScrollPosition> {
    let el = element::<web_sys::Element>(id)?;
    let top = el.scroll_top();
    Some(HistoryScrollPosition {
        top,
        at_bottom: is_near_bottom(top, el.client_height(), el.scroll_height()),
    })
}

fn is_near_bottom(scroll_top: i32, client_height: i32, scroll_height: i32) -> bool {
    scroll_top + client_height >= scroll_height - 30
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_follow_threshold_distinguishes_history_from_latest() {
        assert!(!is_near_bottom(400, 500, 1_000));
        assert!(is_near_bottom(470, 500, 1_000));
        assert!(is_near_bottom(500, 500, 1_000));
    }

    #[test]
    fn reconnect_keeps_only_loaded_history_without_a_rewrite() {
        let previous = HistoryEpoch {
            session: 3,
            revision: 1,
        };
        let mut next = previous;
        next.session += 1;
        assert!(!reconnect(previous, next, false));
        assert!(reconnect(previous, next, true));
        next.revision += 1;
        assert!(!reconnect(previous, next, true));
    }

    #[test]
    fn replies_cannot_cross_navigation_rewrite_session_or_dropped_view() {
        let dom = VirtualDom::new(|| rsx! {});
        let mut view = dom.in_runtime(|| ViewSignals {
            agent: Signal::new_in_scope("a".to_string(), ScopeId::ROOT),
            navigation: Signal::new_in_scope(1u64, ScopeId::ROOT),
            epoch: Signal::new_in_scope(
                HistoryEpoch {
                    session: 0,
                    revision: 0,
                },
                ScopeId::ROOT,
            ),
            stream: Signal::new_in_scope(HistoryStreamState::default(), ScopeId::ROOT),
        });
        let current = |view: ViewSignals, generation, epoch| {
            view.is_current(&Ticket {
                id: "a".into(),
                generation,
                epoch,
            })
        };
        let epoch = dom.in_runtime(|| view.stream.peek().epoch("a"));
        dom.in_runtime(|| {
            view.epoch.set(HistoryEpoch {
                session: 9,
                revision: 9,
            });
            assert!(!view.is_current(&view.ticket("a".into())));
            view.epoch.set(epoch);
            let issued = view.ticket("a".into());
            assert!(view.is_current(&issued));
            assert!(current(view, 1, epoch));
            view.agent.set("b".into());
            assert!(!current(view, 1, epoch));
            view.agent.set("a".into());
            view.navigation += 1;
            assert!(!view.is_current(&issued));
            assert!(!current(view, 1, epoch));
            view.stream.write().invalidate("a");
            assert!(!current(view, 2, epoch));
            let epoch = view.stream.peek().epoch("a");
            view.stream.write().set_connected(true);
            assert!(!current(view, 2, epoch));
        });
        drop(dom);
        assert!(!current(view, 2, epoch));
    }

    #[test]
    fn live_text_counts_snapshot_chars_apart_from_later_chunks() {
        let mut streaming = StreamingState::default();
        assert_eq!(live_text(&streaming, "a"), None);
        streaming.streams.insert("b".into(), "all live".into());
        assert_eq!(live_text(&streaming, "b"), Some(("all live".into(), 8, 0)));
        streaming.snapshot("a".into(), "界so far".into(), String::new());
        streaming.streams.get_mut("a").unwrap().push_str(" 界");
        assert_eq!(
            live_text(&streaming, "a"),
            Some(("界so far 界".into(), 9, 7))
        );
    }

    #[test]
    fn only_chunks_received_live_are_typed_out() {
        for (visible, total, caught_up, typewriter, shown) in [
            (0, 9, 7, true, 7),
            (8, 9, 7, true, 8),
            (3, 9, 0, true, 3),
            (3, 9, 7, false, 9),
        ] {
            assert_eq!(untyped(visible, total, caught_up, typewriter), shown);
        }
    }

    #[test]
    fn stream_tail_ranks_compacting_over_processing_over_preview() {
        #[component]
        fn Tail(
            compacting: bool,
            executing: bool,
            text: Option<String>,
            reasoning: Option<String>,
        ) -> Element {
            let target = use_signal(|| text.clone());
            let visible_len = use_signal(|| 3);
            let reasoning = use_memo(move || reasoning.clone());
            rsx! {
                StreamTail { compacting, executing, target, visible_len, reasoning }
            }
        }
        let text = || Some("hello".to_string());
        let think = || Some("think".to_string());
        // (compacting, executing, text, reasoning) -> (compacting, processing, preview)
        let cases = [
            (true, true, text(), None, (true, false, true)),
            (true, true, None, None, (true, false, false)),
            (false, true, None, None, (false, true, false)),
            (false, true, Some(String::new()), None, (false, true, false)),
            (false, true, None, think(), (false, false, true)),
            (false, false, text(), None, (false, false, true)),
            (false, false, None, None, (false, false, false)),
        ];
        for (compacting, executing, text, reasoning, expected) in cases {
            let mut dom = VirtualDom::new_with_props(
                Tail,
                TailProps {
                    compacting,
                    executing,
                    text: text.clone(),
                    reasoning,
                },
            );
            dom.rebuild_in_place();
            let html = dioxus_ssr::render(&dom);
            let shown = (
                html.contains("Compacting conversation…"),
                html.contains("Processing…"),
                html.contains("text-good animate-pulse"),
            );
            assert_eq!(shown, expected, "{html}");
            if text.is_some_and(|t| !t.is_empty()) {
                assert!(html.contains("hel") && !html.contains("hello"), "{html}");
            }
        }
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
            let row =
                serde_json::json!({"seq":1,"role":"Assistant","created_at":1.0,"content":"hello"});
            HistorySnapshot {
                entries: vec![serde_json::from_value(row).unwrap()],
                ..Default::default()
            }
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
                history.set(HistorySnapshot {
                    entries: vec![serde_json::from_value(serde_json::json!({
                        "seq":seq,"role":"Assistant","created_at":1.0,"content":"same"
                    }))
                    .unwrap()],
                    ..Default::default()
                });
                generation += 1;
                assert!(
                    matches!(&rows.read()[..], [(_, items::DisplayItem::AssistantMsg(row))] if row.seq == Some(seq))
                );
            }
            rsx! {}
        }
        crate::helpers::testing::check_component(selection);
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
