use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::color::{node_fill, workstream_color};
use crate::models::*;
use crate::net::api::BASE_URL;

const BASE_DELAY_MS: u32 = 1_000;
const MAX_BACKOFF_MS: u32 = 30_000;

/// All context signals needed by SSE event handlers.
#[derive(Clone, Copy)]
pub struct SseSignals {
    pub graph: Signal<GraphState>,
    pub positions: Signal<NodePositions>,
    pub sim: Signal<SimState>,
    pub conn: Signal<ConnectionState>,
    pub dispatcher: Signal<DispatcherState>,
    pub workstreams: Signal<WorkstreamState>,
    pub ui: Signal<UiState>,
    pub particles: Signal<ParticleState>,
    pub history_stream: Signal<HistoryStreamState>,
    pub inbox_stream: Signal<InboxStreamState>,
    pub streaming: Signal<StreamingState>,
    pub ask_user: Signal<AskUserState>,
    pub asked_edges: Signal<AskedEdgesState>,
    pub asked_questions: Signal<AskedQuestionsState>,
    pub files: Signal<FilesState>,
    pub github_auth: Signal<GithubAuthState>,
    pub toasts: Signal<ToastState>,
    pub users: Signal<UsersState>,
    pub current_user: Signal<CurrentUserState>,
    pub integrations: Signal<IntegrationsState>,
    pub provider_keys: Signal<ProviderKeysState>,
    pub tier_models: Signal<TierModelsState>,
    pub models_registry: Signal<ModelsState>,
}

const EVENT_NAMES: &[&str] = &[
    "agent.spawned",
    "agent.terminated",
    "agent.workstream_entered",
    "agent.workstream_exited",
    "message.sent",
    "message.processed",
    "message.deleted",
    "callback.created",
    "callback.fulfilled",
    "callback.failed",
    "agent.ask_user",
    "agent.ask_agent",
    "user.ask_agent",
    "user.callback_fulfilled",
    "user.callback_failed",
    "agent.status_changed",
    "agent.errored",
    "agent.history_updated",
    "workstream.dissolved",
    "agent.compaction_started",
    "agent.compaction_completed",
    "agent.interrupted",
    "agent.stopped",
    // `agents.stopped_all` + `agents.inboxes_cleared` are deliberately NOT
    // registered. The per-agent companions (`agent.stopped` + per-row
    // `message.deleted { reason: "cleared" }`) drive node visual state; the
    // aggregate events are operator-toast-only and each toolbar handler uses
    // the HTTP response body directly. Add handlers here if multiplayer wants
    // other viewers to see "operator wiped everything" feedback.
    "agent.stream_chunk",
    "agent.reasoning_chunk",
    "agent.stream_end",
    "github.connected",
    "github.disconnected",
    "integration.created",
    "integration.updated",
    "integration.deleted",
    "integration.test_failed",
    "trigger.fired",
    "dispatcher.paused",
    "dispatcher.resumed",
    "provider_key.updated",
    "settings.tier_models_updated",
    "settings.default_tier_updated",
    "settings.reasoning_effort_updated",
    "models.updated",
];

/// Connect to the SSE event stream and dispatch events to state signals.
pub fn connect_sse(ctx: SseSignals) {
    let mut conn = ctx.conn;
    let url = format!("{BASE_URL}/events");
    let init = web_sys::EventSourceInit::new();
    init.set_with_credentials(true);
    let es = match web_sys::EventSource::new_with_event_source_init_dict(&url, &init) {
        Ok(es) => es,
        Err(_) => {
            conn.write().sse_connected = false;
            schedule_reconnect(ctx);
            return;
        }
    };

    let es_rc = Rc::new(es);

    let mut dispatcher_bootstrap = ctx.dispatcher;
    let ui_open = ctx.ui;
    let mut asked_reconnect = ctx.asked_questions;
    let on_open = Closure::<dyn FnMut()>::new(move || {
        let mut c = conn.write();
        c.sse_connected = true;
        c.reconnect_attempts = 0;
        c.reconnecting = false;
        drop(c);
        // Dispatcher pause is in-memory only Saturn-side, so the state can flip
        // during our disconnect window. Re-fetch on every (re)connect so the
        // banner reflects truth instead of relying on whatever the last
        // observed SSE event said.
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(status) = crate::net::api::fetch_dispatcher_status().await {
                if let Ok(mut d) = dispatcher_bootstrap.try_write() {
                    d.paused = status.paused;
                    d.paused_since = status.paused_since;
                }
            }
        });
        // Re-backfill the open agent's Asked tab: asks created (or resolved)
        // during the disconnect window never arrived via SSE. Cursor-preserving
        // (`merge_refresh`) so scroll pagination is undisturbed; the upsert
        // dedups against rows already shown.
        if let Some(id) = ui_open.read().selected_node.clone() {
            if !id.is_empty() && !id.starts_with("local-") {
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(rows) =
                        crate::net::api::fetch_asked_questions(&id, ASKED_PAGE_SIZE as u32, 0).await
                    {
                        let fetched: Vec<AskedQuestion> =
                            rows.into_iter().map(Into::into).collect();
                        if let Ok(mut a) = asked_reconnect.try_write() {
                            a.merge_refresh(id, fetched);
                        }
                    }
                });
            }
        }
    });
    es_rc.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();

    let es_for_error = es_rc.clone();
    let on_error = Closure::<dyn FnMut()>::new(move || {
        let ready_state = es_for_error.ready_state();
        conn.write().sse_connected = false;
        if ready_state == 2 {
            es_for_error.close();
            schedule_reconnect(ctx);
        }
    });
    es_rc.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();

    // One named listener per event for browser-side filtering, but each
    // listener parses the payload once and forwards the typed variant to
    // the central dispatch.
    for name in EVENT_NAMES {
        register_event(&es_rc, name, ctx);
    }
}

fn register_event(es: &web_sys::EventSource, event_name: &str, ctx: SseSignals) {
    let name_owned = event_name.to_string();
    let closure =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |evt: web_sys::MessageEvent| {
            if let Some(data) = evt.data().as_string() {
                match serde_json::from_str::<SseEvent>(&data) {
                    Ok(parsed) => {
                        if matches!(
                            parsed,
                            SseEvent::AgentStatusChanged { .. }
                                | SseEvent::AgentTerminated { .. }
                                | SseEvent::AgentErrored { .. }
                                | SseEvent::AgentStopped { .. }
                                | SseEvent::AgentInterrupted { .. }
                        ) {
                            crate::trace!("[SSE rx] {} {}", name_owned, data);
                        }
                        dispatch(parsed, ctx);
                    }
                    Err(e) => {
                        crate::trace_warn!(
                            "[SSE parse error] event={} err={} data={}",
                            name_owned,
                            e,
                            data
                        );
                    }
                }
                let mut conn = ctx.conn;
                update_timestamp(&mut conn);
            }
        });
    es.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref())
        .unwrap();
    closure.forget();
}

fn dispatch(event: SseEvent, ctx: SseSignals) {
    match event {
        SseEvent::AgentSpawned {
            id,
            parent_id,
            title,
            role,
            ephemeral_parent_id,
        } => handle_agent_spawned(ctx, id, parent_id, title, role, ephemeral_parent_id),
        SseEvent::AgentTerminated { id, .. } => handle_agent_terminated(ctx, id),
        SseEvent::AgentWorkstreamEntered { id, workstream } => {
            handle_workstream_entered(ctx, id, workstream)
        }
        SseEvent::AgentWorkstreamExited { id, workstream } => {
            handle_workstream_exited(ctx, id, workstream)
        }
        SseEvent::MessageSent {
            id,
            sender,
            to,
            msg_type,
            payload,
            created_at,
            workstream: _,
            attachments,
        } => handle_message_sent(
            ctx,
            id,
            sender,
            to,
            msg_type,
            payload,
            created_at,
            attachments,
        ),
        SseEvent::MessageProcessed { id, agent_id } => handle_message_processed(ctx, id, agent_id),
        SseEvent::MessageDeleted { id, agent_id, .. } => handle_message_deleted(ctx, id, agent_id),
        SseEvent::CallbackCreated { id, from, to } => handle_callback_created(ctx, id, from, to),
        SseEvent::CallbackFulfilled {
            id,
            response,
            options,
        } => {
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.remove(&id);
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &id,
                AskedQuestionStatus::Resolved {
                    response,
                    options,
                    at: now,
                },
            );
            handle_callback_cleanup(ctx, id);
        }
        SseEvent::CallbackFailed { id, reason } => {
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.remove(&id);
            let now = js_sys::Date::now();
            ctx.asked_questions
                .clone()
                .write()
                .update_status(&id, AskedQuestionStatus::Failed { reason, at: now });
            handle_callback_cleanup(ctx, id);
        }
        SseEvent::AgentHistoryUpdated { agent_id, entry } => {
            handle_history_updated(ctx, agent_id, entry)
        }
        SseEvent::AgentStatusChanged { id, status } => handle_status_changed(ctx, id, status),
        SseEvent::AgentErrored { id, error_message } => {
            handle_agent_errored(ctx, id, error_message)
        }
        SseEvent::WorkstreamDissolved { workstream } => {
            handle_workstream_dissolved(ctx, workstream)
        }
        SseEvent::AgentCompactionStarted { agent_id, .. } => {
            handle_compaction_started(ctx, agent_id)
        }
        SseEvent::AgentCompactionCompleted { agent_id, .. } => {
            handle_compaction_completed(ctx, agent_id)
        }
        SseEvent::AgentStreamChunk { agent_id, content } => {
            handle_stream_chunk(ctx, agent_id, content)
        }
        SseEvent::AgentReasoningChunk { agent_id, content } => {
            handle_reasoning_chunk(ctx, agent_id, content)
        }
        SseEvent::AgentStreamEnd { agent_id } => handle_stream_end(ctx, agent_id),
        SseEvent::AgentInterrupted { id } => handle_agent_interrupted(ctx, id),
        SseEvent::AgentStopped { id, was_executing } => {
            handle_agent_stopped(ctx, id, was_executing)
        }
        SseEvent::AgentAskUser {
            agent_id,
            agent_title,
            callback_id,
            question,
            options,
            target_user,
            purpose,
        } => handle_ask_user(
            ctx,
            agent_id,
            agent_title,
            callback_id,
            question,
            options,
            target_user,
            purpose,
        ),
        SseEvent::AgentAskAgent {
            asker_id,
            target_id,
            fork_id,
            callback_id,
            question,
            options,
        } => {
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.insert(
                callback_id.clone(),
                AskedEdge {
                    asker_id: asker_id.clone(),
                    target_id: target_id.clone(),
                },
            );
            ctx.asked_questions.clone().write().push(
                target_id,
                AskedQuestion {
                    callback_id,
                    asker: Asker::Agent(asker_id),
                    fork_id,
                    question,
                    options,
                    asked_at: js_sys::Date::now(),
                    status: AskedQuestionStatus::Pending,
                },
            );
        }
        // No asked-edge for user-asker: no user node to anchor to. The fork
        // orbiting the target already conveys "something is happening at that
        // target". Asker provenance + Q&A history lives in the Asked tab.
        SseEvent::UserAskAgent {
            user_id,
            target_id,
            fork_id,
            callback_id,
            question,
            options,
        } => {
            ctx.asked_questions.clone().write().push(
                target_id,
                AskedQuestion {
                    callback_id,
                    asker: Asker::User(user_id),
                    fork_id,
                    question,
                    options,
                    asked_at: js_sys::Date::now(),
                    status: AskedQuestionStatus::Pending,
                },
            );
        }
        SseEvent::UserCallbackFulfilled {
            callback_id,
            user_id,
            response,
            options,
        } => {
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &callback_id,
                AskedQuestionStatus::Resolved {
                    response: response.clone(),
                    options,
                    at: now,
                },
            );
            handle_user_callback_fulfilled(ctx, user_id, response);
        }
        SseEvent::UserCallbackFailed {
            callback_id,
            user_id,
            reason,
        } => {
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &callback_id,
                AskedQuestionStatus::Failed {
                    reason: reason.clone(),
                    at: now,
                },
            );
            handle_user_callback_failed(ctx, user_id, reason);
        }
        SseEvent::GithubConnected {
            github_login,
            by_user_id,
        } => handle_github_connected(ctx, github_login, by_user_id),
        SseEvent::GithubDisconnected { by_user_id } => handle_github_disconnected(ctx, by_user_id),
        SseEvent::IntegrationCreated { agent_id, .. } => handle_integration_created(ctx, agent_id),
        SseEvent::IntegrationUpdated { id, agent_id, .. } => {
            handle_integration_updated(ctx, id, agent_id)
        }
        SseEvent::IntegrationDeleted { id, agent_id, .. } => {
            handle_integration_deleted(ctx, id, agent_id)
        }
        SseEvent::IntegrationTestFailed { reason, .. } => {
            handle_integration_test_failed(ctx, reason)
        }
        SseEvent::TriggerFired { agent_id, .. } => handle_trigger_fired(ctx, agent_id),
        SseEvent::DispatcherPaused { paused_since } => handle_dispatcher_paused(ctx, paused_since),
        SseEvent::DispatcherResumed => handle_dispatcher_resumed(ctx),
        SseEvent::ProviderKeyUpdated { provider, kind, .. } => {
            handle_provider_key_updated(ctx, provider, kind)
        }
        SseEvent::TierModelsUpdated { tier, model, .. } => {
            handle_tier_models_updated(ctx, tier, model)
        }
        SseEvent::DefaultTierUpdated { tier, .. } => handle_default_tier_updated(ctx, tier),
        SseEvent::ReasoningEffortUpdated { value, .. } => {
            handle_reasoning_effort_updated(ctx, value)
        }
        SseEvent::ModelsUpdated { .. } => handle_models_updated(ctx),
    }
}

fn handle_agent_spawned(
    ctx: SseSignals,
    id: String,
    parent_id: Option<String>,
    title: String,
    role: Option<String>,
    ephemeral_parent_id: Option<String>,
) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        mut ui,
        ..
    } = ctx;
    let mut g = graph.write();

    let local_match = g
        .nodes
        .iter()
        .find(|(k, n)| k.starts_with("local-") && n.title == title)
        .map(|(k, _)| k.clone());

    if let Some(local_id) = local_match {
        if let Some(mut existing) = g.nodes.remove(&local_id) {
            existing.id = id.clone();
            g.nodes.insert(id.clone(), existing);
        }
        drop(g);
        {
            let mut pos_w = positions.write();
            if let Some(pos) = pos_w.positions.remove(&local_id) {
                pos_w.positions.insert(id.clone(), pos);
            }
        }
        let mut ui_w = ui.write();
        if ui_w.selected_node.as_deref() == Some(&local_id) {
            ui_w.selected_node = Some(id.clone());
        }
        if let Some(card) = ui_w.cards.remove(&local_id) {
            ui_w.cards.insert(id.clone(), card);
        }
    } else {
        let node = AgentNode::new(
            id.clone(),
            title,
            role,
            parent_id.clone(),
            ephemeral_parent_id,
        );

        let hash = id
            .bytes()
            .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
        let offset = 30.0 + (hash % 40) as f64;

        let pos_r = positions.read();
        let (base_x, base_y) = if let Some(ref pid) = parent_id {
            pos_r.xy(pid).unwrap_or((0.0, 0.0))
        } else {
            let pos_count = pos_r.positions.len() as f64;
            if pos_count > 0.0 {
                let cx = pos_r.positions.values().map(|p| p.x).sum::<f64>() / pos_count;
                let cy = pos_r.positions.values().map(|p| p.y).sum::<f64>() / pos_count;
                (cx, cy)
            } else {
                (0.0, 0.0)
            }
        };
        drop(pos_r);

        let spawn_x = base_x + angle.cos() * offset;
        let spawn_y = base_y + angle.sin() * offset;

        // Ephemerals: skip spawn edge entirely (their parent_id mirrors the
        // *target's* parent, not the asker — drawing a spawn line would be
        // misleading). The orbit relationship + asked-edge convey the actual
        // semantic. For initial placement, anchor at the target so the orbit
        // step's next frame lands the fork in the right ring.
        let is_ephemeral = node.ephemeral_parent_id.is_some();
        let (init_x, init_y) = if let Some(ref eph_pid) = node.ephemeral_parent_id {
            positions.read().xy(eph_pid).unwrap_or((spawn_x, spawn_y))
        } else {
            (spawn_x, spawn_y)
        };
        if !is_ephemeral {
            if let Some(ref pid) = parent_id {
                g.ensure_edge(pid.clone(), id.clone());
            }
        }
        let inserted = !g.nodes.contains_key(&id);
        g.nodes.entry(id.clone()).or_insert(node);
        drop(g);
        if inserted {
            positions
                .write()
                .insert(id, crate::models::Position::at(init_x, init_y));
        }
    }
    sim.write().running = true;
}

fn handle_agent_terminated(ctx: SseSignals, id: String) {
    let SseSignals {
        mut graph,
        mut positions,
        mut particles,
        mut sim,
        mut workstreams,
        mut ui,
        mut asked_edges,
        mut streaming,
        ..
    } = ctx;

    // Defensive cleanup: drop any in-flight streaming preview for this
    // agent. Termination is a clean cut — there will be no `stream_end`
    // event to flush this naturally. Without this, an agent that
    // terminates mid-stream leaves a pulsing "streaming" bubble in chat
    // until the next session.
    {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }

    // Detect ephemeral + snapshot color BEFORE mutating status. The dust
    // matches the orbit ring the user just saw: workstream color if any,
    // else the pre-terminated status stroke. Position is captured separately
    // — if it's missing (race between spawn and terminate), we still remove
    // the node but skip the burst rather than leaking a phantom node.
    let ephemeral_data: Option<(Option<(f64, f64)>, String)> = {
        let g = graph.read();
        match g.nodes.get(&id) {
            Some(node) if node.is_ephemeral() => {
                let color = node
                    .workstream
                    .as_deref()
                    .map(workstream_color)
                    .unwrap_or_else(|| node_fill(&node.status).to_string());
                let pos = positions.read().xy(&id);
                Some((pos, color))
            }
            _ => None,
        }
    };

    if let Some((pos, color)) = ephemeral_data {
        // Ephemeral fork: dissolve, then remove the node so there isn't a
        // static dead dot left behind. `sync_agent_ids` in the orbit step
        // drops the stale id from `ephemeral_ids` on the next tick.
        crate::trace!(
            "[status] terminate id={} path=ephemeral pos={:?} (remove node)",
            id,
            pos
        );
        graph.write().nodes.remove(&id);
        positions.write().positions.remove(&id);

        if let Some((bx, by)) = pos {
            let dust = generate_dust(BURST_PARTICLE_COUNT);
            let mut pw = particles.write();
            let key = pw.next_key();
            pw.bursts.push(BurstSpawn {
                key,
                x: bx,
                y: by,
                color,
                spawn_at: js_sys::Date::now(),
                dust,
            });
            let burst_count = pw.bursts.len();
            drop(pw);
            crate::trace!(
                "[status] burst spawned id={} key={} at=({:.1},{:.1}) bursts_queue={}",
                id,
                key,
                bx,
                by,
                burst_count
            );

            // Keep the rAF awake so the expiry sweep runs once the burst
            // ends. The wake condition already covers
            // `!particles.is_empty()`; this is belt-and-suspenders against
            // any edge case where the rAF was already deep-idle.
            sim.write().running = true;
        } else {
            crate::trace_warn!(
                "[status] burst SKIPPED id={} — no position recorded (fork removed without poof)",
                id
            );
        }
    } else {
        // Persistent agent: existing behavior. Stay on canvas at the
        // terminated rendering so users can see who died.
        let ws_to_cleanup = {
            let mut g = graph.write();
            let prev_status = g.nodes.get(&id).map(|n| n.status.label()).unwrap_or("?");
            let node_present = g.nodes.contains_key(&id);
            crate::trace!(
                "[status] terminate id={} path=persistent prev={} node_present={} -> Terminated",
                id,
                prev_status,
                node_present
            );
            g.nodes.get_mut(&id).and_then(|node| {
                let ws = node.workstream.take();
                node.status = AgentStatus::Terminated;
                ws
            })
        };
        if let Some(ws_id) = ws_to_cleanup {
            let mut ws = workstreams.write();
            if let Some(info) = ws.workstreams.get_mut(&ws_id) {
                info.agent_count = info.agent_count.saturating_sub(1);
                if info.agent_count == 0 {
                    ws.workstreams.remove(&ws_id);
                }
            }
        }
    }

    let mut ui_w = ui.write();
    if ui_w.selected_node.as_deref() == Some(id.as_str()) {
        ui_w.selected_node = None;
    }
    drop(ui_w);

    // Clean asked-edge entries pointing to/from this agent. Normally the edge
    // is removed when its callback resolves, but if SSE delivers
    // `agent.terminated` ahead of the matching `callback.fulfilled` /
    // `callback.failed` (e.g. cascade termination), the entry would leak.
    asked_edges
        .write()
        .by_callback
        .retain(|_, ask| ask.asker_id != id && ask.target_id != id);
}

fn handle_workstream_entered(ctx: SseSignals, id: String, workstream: String) {
    let SseSignals {
        mut graph,
        mut workstreams,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.workstream = Some(workstream.clone());
    }
    drop(g);
    let mut ws = workstreams.write();
    let entry = ws
        .workstreams
        .entry(workstream.clone())
        .or_insert_with(|| WorkstreamInfo {
            id: workstream.clone(),
            agent_count: 0,
            color: workstream_color(&workstream),
        });
    entry.agent_count += 1;
}

fn handle_workstream_exited(ctx: SseSignals, id: String, workstream: String) {
    let SseSignals {
        mut graph,
        mut workstreams,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.workstream = None;
    }
    drop(g);
    let mut ws = workstreams.write();
    if let Some(info) = ws.workstreams.get_mut(&workstream) {
        info.agent_count = info.agent_count.saturating_sub(1);
        if info.agent_count == 0 {
            ws.workstreams.remove(&workstream);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_message_sent(
    ctx: SseSignals,
    id: String,
    sender: MessageSender,
    to: String,
    msg_type: String,
    payload: String,
    created_at: i64,
    attachments: Vec<String>,
) {
    let SseSignals {
        mut graph,
        positions,
        mut sim,
        mut particles,
        mut inbox_stream,
        ..
    } = ctx;
    let inbox_msg = InboxMessage {
        id: id.clone(),
        sender: None,
        from_agent: sender.id.clone(),
        msg_type: MessageType::parse(&msg_type),
        payload,
        processed: false,
        created_at,
        attachments,
        callback_id: None,
    };
    let mut stream = inbox_stream.write();
    stream.push_new(to.clone(), inbox_msg);
    stream.invalidate_agent(&to);
    drop(stream);

    let is_synthetic = sender.kind == "system" || sender.kind == "user";

    let parsed_type = crate::models::MessageType::parse(&msg_type);
    let color = crate::helpers::color::message_type_color(&parsed_type).to_string();

    let mut g = graph.write();
    if is_synthetic {
        // Human users have no graph node — they appear as cursors/bubbles, not
        // nodes — so skip edge + particle and just bump the inbox counter.
        if let Some(target) = g.nodes.get_mut(&to) {
            target.inbox_count += 1;
        }
        return;
    }
    let from_id = sender.id.unwrap_or_default();
    // Skip persistent edge creation if either side is an ephemeral fork. The
    // asker→target asked-edge + orbit ring already convey the relationship;
    // a permanent message edge to/from a fork would survive past the fork's
    // ~1s lifetime and clutter the graph.
    let from_is_ephemeral = g.nodes.get(&from_id).is_some_and(|n| n.is_ephemeral());
    let to_is_ephemeral = g.nodes.get(&to).is_some_and(|n| n.is_ephemeral());
    if !from_is_ephemeral && !to_is_ephemeral {
        let edge = g.ensure_edge(from_id.clone(), to.clone());
        edge.message_count += 1;
        edge.last_message_at = Some(js_sys::Date::now() / 1000.0);
    }
    if let Some(target) = g.nodes.get_mut(&to) {
        target.inbox_count += 1;
    }
    drop(g);

    // Skip particle spawn when tab is hidden — events queue and replay all at
    // once on refocus, producing a flurry. State above is already updated.
    let tab_hidden = web_sys::window()
        .and_then(|w| w.document())
        .map(|d| d.hidden())
        .unwrap_or(false);
    if !tab_hidden {
        // Re-route particles through an ephemeral fork's parent. Forks live
        // ~1s and terminate immediately after responding, so a particle
        // anchored to the fork freezes/vanishes mid-flight (target's
        // position gets removed by the dissolution step). Substituting the
        // fork's `ephemeral_parent_id` (the agent the user/asker actually
        // asked) keeps the particle anchored to a stable node. Purely
        // visual — message routing through Saturn is unchanged.
        let (particle_from, particle_to) = {
            let g = graph.read();
            let from_via_parent = g
                .nodes
                .get(&from_id)
                .and_then(|n| n.ephemeral_parent_id.clone())
                .unwrap_or_else(|| from_id.clone());
            let to_via_parent = g
                .nodes
                .get(&to)
                .and_then(|n| n.ephemeral_parent_id.clone())
                .unwrap_or_else(|| to.clone());
            (from_via_parent, to_via_parent)
        };
        let endpoints = {
            let pos = positions.read();
            match (pos.xy(&particle_from), pos.xy(&particle_to)) {
                (Some(from_xy), Some(to_xy)) => Some((from_xy, to_xy)),
                _ => None,
            }
        };
        if let Some(((fx, fy), _)) = endpoints {
            let mut pw = particles.write();
            let key = pw.next_key();
            pw.particles.push(ActiveParticle {
                key,
                from_id: particle_from,
                to_id: particle_to,
                from_x: fx,
                from_y: fy,
                color,
                spawn_at: js_sys::Date::now(),
            });
            let len = pw.particles.len();
            if len > crate::models::PARTICLE_CAP_HIGH {
                pw.particles.drain(..len - crate::models::PARTICLE_CAP_LOW);
            }
            drop(pw);
        }
    }

    sim.write().running = true;
}

fn handle_message_processed(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut graph,
        mut inbox_stream,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.inbox_count = node.inbox_count.saturating_sub(1);
    }
    drop(g);

    let mut stream = inbox_stream.write();
    stream.push_processed(agent_id.clone(), id);
    stream.invalidate_agent(&agent_id);
}

/// Inbox row removed before processing (user click, bulk clear, future cascade).
/// Mirrors `handle_message_processed` — same `inbox_count` decrement, same
/// invalidation bump — but pushes into the `removed_ids` channel so the
/// `agent_panel` drain effect retains the row out of view entirely instead of
/// merely marking it processed.
fn handle_message_deleted(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut graph,
        mut inbox_stream,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.inbox_count = node.inbox_count.saturating_sub(1);
    }
    drop(g);

    let mut stream = inbox_stream.write();
    stream.push_removed(agent_id.clone(), id);
    stream.invalidate_agent(&agent_id);
}

fn handle_callback_created(ctx: SseSignals, id: String, from: String, to: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(edge) = g.find_edge_mut(&from, &to) {
        edge.pending_callbacks.insert(id);
    }
}

fn handle_callback_cleanup(ctx: SseSignals, id: String) {
    let SseSignals {
        mut graph,
        mut ask_user,
        ..
    } = ctx;
    let mut g = graph.write();
    for edge in g.edges.values_mut() {
        edge.pending_callbacks.remove(&id);
    }
    drop(g);
    ask_user.write().pending.retain(|q| q.callback_id != id);
}

#[allow(clippy::too_many_arguments)]
fn handle_ask_user(
    ctx: SseSignals,
    agent_id: String,
    agent_title: String,
    callback_id: String,
    question: String,
    options: Vec<String>,
    target_user: Option<String>,
    purpose: Option<String>,
) {
    let SseSignals {
        mut ask_user,
        mut toasts,
        current_user,
        ..
    } = ctx;
    let now = js_sys::Date::now() / 1000.0;
    // Only toast when the ask is for *this* user — questions targeted at
    // someone else still arrive on our SSE stream (multiplayer), but
    // notifying us would be noise. `target_user: None` means "anyone can
    // answer," so we DO want the toast in that case.
    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let for_me = match (&target_user, &my_id) {
        (None, _) => true,
        (Some(tid), Some(mid)) => tid == mid,
        (Some(_), None) => false,
    };
    if for_me {
        let is_credential = purpose
            .as_deref()
            .is_some_and(|p| p.ends_with("_credential"));
        let msg = if is_credential {
            format!("{agent_title} is requesting a credential \u{1F512}")
        } else {
            format!("{agent_title} is asking you a question")
        };
        toasts.write().push(ToastKind::Info, msg);
    }
    let q = PendingQuestion {
        agent_id,
        agent_title,
        callback_id,
        question,
        options,
        target_user,
        purpose,
        created_at: now,
    };
    ask_user.write().pending.push(q);
}

fn handle_user_callback_fulfilled(ctx: SseSignals, user_id: String, response: String) {
    // Only toast if the recipient is the *current* user — other users' asks
    // also stream through this event in multiplayer.
    let SseSignals {
        current_user,
        mut toasts,
        ..
    } = ctx;
    let is_me = current_user
        .read()
        .user
        .as_ref()
        .is_some_and(|u| u.id == user_id);
    if !is_me {
        return;
    }
    let preview = crate::helpers::format::truncate_text(&response, 140);
    toasts
        .write()
        .push(ToastKind::Success, format!("Answered: {preview}"));
}

fn handle_user_callback_failed(ctx: SseSignals, user_id: String, reason: String) {
    let SseSignals {
        current_user,
        mut toasts,
        ..
    } = ctx;
    let is_me = current_user
        .read()
        .user
        .as_ref()
        .is_some_and(|u| u.id == user_id);
    if !is_me {
        return;
    }
    let friendly = crate::helpers::format::friendly_callback_reason(&reason);
    toasts
        .write()
        .push(ToastKind::Error, format!("Ask failed: {friendly}"));
}

fn handle_status_changed(ctx: SseSignals, id: String, status: String) {
    let SseSignals {
        mut graph,
        mut streaming,
        ..
    } = ctx;
    let new_status = match status.as_str() {
        "executing" => AgentStatus::Executing,
        "idle" => AgentStatus::Idle,
        "errored" => AgentStatus::Errored,
        "terminated" => AgentStatus::Terminated,
        _ => AgentStatus::Idle,
    };
    // Drop any in-flight streaming preview when the agent leaves Executing.
    // Same reason as the matching cleanup in `handle_agent_terminated`: a
    // status transition off Executing means no further chunks will arrive
    // for the current stream, so any lingering preview is stale.
    let leaves_executing = new_status != AgentStatus::Executing;

    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        // Keep `interrupted` set across the post-interruption idle tick so the
        // indicator stays visible until the agent resumes work.
        if new_status == AgentStatus::Executing {
            node.interrupted = false;
        }
        // Mirror Saturn's atomic clear: leaving errored (typically via /retry
        // → status_changed{idle}) drops the banner alongside the status flip.
        if new_status != AgentStatus::Errored {
            node.error_message = None;
        }
        node.status = new_status.clone();
        crate::trace!(
            "[status] status_changed id={} {} -> {}",
            id,
            prev,
            new_status.label()
        );
    } else {
        crate::trace_warn!(
            "[status] status_changed id={} target=Missing -> {} (node not in graph)",
            id,
            new_status.label()
        );
    }
    drop(g);

    if leaves_executing {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }
}

fn handle_agent_errored(ctx: SseSignals, id: String, error_message: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        // Both fields set here — the paired `agent.status_changed{errored}`
        // event is idempotent on status. Setting both keeps us correct under
        // either arrival order.
        node.status = AgentStatus::Errored;
        node.error_message = Some(error_message);
        crate::trace!("[status] errored id={} {} -> errored", id, prev);
    } else {
        crate::trace_warn!("[status] errored id={} (node not in graph)", id);
    }
}

fn handle_history_updated(ctx: SseSignals, agent_id: String, entry: HistoryEntry) {
    let SseSignals {
        mut history_stream,
        mut files,
        ..
    } = ctx;
    let file_refs = crate::helpers::files::parse_file_refs(&entry, &agent_id);
    if !file_refs.is_empty() {
        let mut fs = files.write();
        for fr in file_refs {
            fs.insert_unique(fr);
        }
    }
    history_stream.write().push(agent_id, entry);
}

fn handle_workstream_dissolved(ctx: SseSignals, workstream: String) {
    let SseSignals {
        mut workstreams, ..
    } = ctx;
    workstreams.write().workstreams.remove(&workstream);
}

fn handle_compaction_started(ctx: SseSignals, agent_id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.compacting = true;
    }
}

fn handle_compaction_completed(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut graph,
        mut history_stream,
        ..
    } = ctx;
    {
        let mut g = graph.write();
        if let Some(node) = g.nodes.get_mut(&agent_id) {
            node.compacting = false;
        }
    }
    // Saturn rewrote this agent's history (N entries → 1 summary row); invalidate
    // our cached view so the SSE buffer doesn't merge stale pre-compaction
    // entries back in.
    history_stream.write().invalidate(&agent_id);
}

fn handle_agent_interrupted(ctx: SseSignals, id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}

fn handle_agent_stopped(ctx: SseSignals, id: String, was_executing: bool) {
    // Saturn does NOT flip status here — the executor's post-turn cleanup handles
    // Executing→Idle when the interrupted turn unwinds. We mirror the existing
    // interrupted badge if a turn was actually in flight; otherwise (no-op stop
    // on an idle agent) there's nothing to surface from the SSE side. The
    // button's onclick handles toast feedback for the operator who pressed it.
    if !was_executing {
        return;
    }
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}

fn handle_stream_chunk(ctx: SseSignals, agent_id: String, content: String) {
    let SseSignals { mut streaming, .. } = ctx;
    streaming
        .write()
        .streams
        .entry(agent_id)
        .or_default()
        .push_str(&content);
}

fn handle_reasoning_chunk(ctx: SseSignals, agent_id: String, content: String) {
    let SseSignals { mut streaming, .. } = ctx;
    streaming
        .write()
        .reasoning
        .entry(agent_id)
        .or_default()
        .push_str(&content);
}

fn handle_stream_end(ctx: SseSignals, agent_id: String) {
    let SseSignals { mut streaming, .. } = ctx;
    let mut st = streaming.write();
    st.streams.remove(&agent_id);
    st.reasoning.remove(&agent_id);
}

fn handle_github_connected(ctx: SseSignals, github_login: String, by_user_id: String) {
    let SseSignals {
        mut toasts,
        github_auth,
        current_user,
        users,
        ..
    } = ctx;
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts.write().push(
        ToastKind::Success,
        format!("{who} connected GitHub as @{github_login}"),
    );
    let mut ga = github_auth;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(state) = crate::net::api::fetch_github_status().await {
            ga.set(state);
        }
    });
}

fn handle_github_disconnected(ctx: SseSignals, by_user_id: String) {
    let SseSignals {
        mut toasts,
        mut github_auth,
        current_user,
        users,
        ..
    } = ctx;
    github_auth.set(GithubAuthState::Disconnected);
    let who = resolve_actor(&by_user_id, &current_user, &users);
    toasts
        .write()
        .push(ToastKind::Info, format!("{who} disconnected GitHub"));
}

fn handle_integration_created(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    integrations.write().invalidate_agent(&agent_id);
}

fn handle_integration_updated(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.details.remove(&id);
    s.invalidate_agent(&agent_id);
}

fn handle_integration_deleted(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    let mut s = integrations.write();
    s.forget(&id);
    s.invalidate_agent(&agent_id);
}

fn handle_trigger_fired(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut integrations, ..
    } = ctx;
    integrations.write().invalidate_agent(&agent_id);
}

fn handle_integration_test_failed(ctx: SseSignals, reason: String) {
    let SseSignals { mut toasts, .. } = ctx;
    toasts.write().push(
        ToastKind::Error,
        format!("Integration test failed: {reason}"),
    );
}

fn handle_dispatcher_paused(ctx: SseSignals, paused_since: u64) {
    let SseSignals { mut dispatcher, .. } = ctx;
    let mut d = dispatcher.write();
    d.paused = true;
    d.paused_since = Some(paused_since);
}

fn handle_dispatcher_resumed(ctx: SseSignals) {
    let SseSignals { mut dispatcher, .. } = ctx;
    let mut d = dispatcher.write();
    d.paused = false;
    d.paused_since = None;
}

fn handle_provider_key_updated(ctx: SseSignals, provider: String, kind: String) {
    let SseSignals {
        mut provider_keys, ..
    } = ctx;
    let value = kind == "set";
    provider_keys.write().summary.set(&provider, value);
}

fn handle_tier_models_updated(ctx: SseSignals, _tier: String, _model: Option<String>) {
    // Never trust the SSE payload's `model` field — it has been observed to
    // diverge from what Saturn actually persists. Refetch GET instead.
    //
    // Suppress the refetch entirely when a local POST is in flight: the
    // POST-success refetch is canonical, and a parallel SSE refetch can
    // overtake it and write a stale read-path response, silently reverting
    // the user's selection. The re-check after `.await` covers the case
    // where the user starts a new POST between the gate and the fetch.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
    if tier_models.read().tier_models_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_tier_models().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.tier_models_pending == 0 {
                    st.tiers = fresh;
                }
            }
        }
    });
}

fn handle_default_tier_updated(ctx: SseSignals, _tier: String) {
    // Same gating as `handle_tier_models_updated`.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
    if tier_models.read().default_tier_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_default_tier().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.default_tier_pending == 0 {
                    st.default_tier = fresh;
                }
            }
        }
    });
}

fn handle_reasoning_effort_updated(ctx: SseSignals, _value: String) {
    // Same gating as `handle_default_tier_updated` — refetch is canonical,
    // suppressed while a local POST is in flight.
    let SseSignals {
        mut tier_models, ..
    } = ctx;
    if tier_models.read().default_reasoning_effort_pending > 0 {
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(fresh) = crate::net::api::fetch_default_reasoning_effort().await {
            if let Ok(mut st) = tier_models.try_write() {
                if st.default_reasoning_effort_pending == 0 {
                    st.default_reasoning_effort = fresh;
                }
            }
        }
    });
}

/// `models.updated` fires alongside `provider_key.updated` whenever the
/// server-computed `dispatchable` set may have shifted. The payload's
/// `provider` field is just a hint — we re-fetch the whole list rather than
/// patching one entry, since the cost is small (one GET, <2KB) and the
/// invalidation is rare. Could be made surgical if it becomes a hot path.
fn handle_models_updated(ctx: SseSignals) {
    let SseSignals {
        mut models_registry,
        ..
    } = ctx;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(models) = crate::net::api::fetch_models().await {
            if let Ok(mut st) = models_registry.try_write() {
                st.models = models;
                st.loaded = true;
            }
        }
    });
}

/// Resolve a user_id into a toast-friendly actor string: "You" when it matches
/// the current user, `@<display_name>` when known, otherwise a truncated id.
fn resolve_actor(
    user_id: &str,
    current_user: &Signal<CurrentUserState>,
    users: &Signal<UsersState>,
) -> String {
    if let Some(u) = current_user.read().user.as_ref() {
        if u.id == user_id {
            return "You".to_string();
        }
    }
    if let Some(user) = users.read().users.get(user_id) {
        return format!("@{}", user.display_name);
    }
    let short: String = user_id.chars().take(8).collect();
    format!("user {short}")
}

fn schedule_reconnect(ctx: SseSignals) {
    let mut conn = ctx.conn;
    {
        let mut c = conn.write();
        if c.reconnecting {
            return;
        }
        c.reconnecting = true;
    }

    wasm_bindgen_futures::spawn_local(async move {
        let attempts = {
            let mut c = conn.write();
            c.reconnect_attempts += 1;
            c.reconnect_attempts
        };

        let delay = BASE_DELAY_MS
            .saturating_mul(2u32.saturating_pow(attempts.saturating_sub(1)))
            .min(MAX_BACKOFF_MS);

        crate::trace!("[SSE] reconnecting in {}ms (attempt {})", delay, attempts);

        gloo_timers::future::TimeoutFuture::new(delay).await;

        if conn.read().sse_connected {
            conn.write().reconnecting = false;
            return;
        }

        conn.write().reconnecting = false;
        connect_sse(ctx);
    });
}

fn update_timestamp(conn: &mut Signal<ConnectionState>) {
    conn.write().last_event_at = Some(js_sys::Date::now() / 1000.0);
}
