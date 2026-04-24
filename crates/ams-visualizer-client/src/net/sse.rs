use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::color::workstream_color;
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
    pub workstreams: Signal<WorkstreamState>,
    pub ui: Signal<UiState>,
    pub particles: Signal<ParticleState>,
    pub history_stream: Signal<HistoryStreamState>,
    pub inbox_stream: Signal<InboxStreamState>,
    pub streaming: Signal<StreamingState>,
    pub ask_user: Signal<AskUserState>,
    pub files: Signal<FilesState>,
    pub github_auth: Signal<GithubAuthState>,
    pub toasts: Signal<ToastState>,
    pub users: Signal<UsersState>,
    pub current_user: Signal<CurrentUserState>,
}

/// Connect to the SSE event stream and dispatch events to state signals.
pub fn connect_sse(ctx: SseSignals) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        mut conn,
        mut workstreams,
        mut ui,
        mut particles,
        mut history_stream,
        mut inbox_stream,
        mut streaming,
        mut ask_user,
        mut files,
        mut github_auth,
        mut toasts,
        users,
        current_user,
    } = ctx;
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

    // On open — reset counters
    let on_open = Closure::<dyn FnMut()>::new(move || {
        let mut c = conn.write();
        c.sse_connected = true;
        c.reconnect_attempts = 0;
        c.reconnecting = false;
    });
    es_rc.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();

    // On error — check if permanently closed, schedule reconnect
    let es_for_error = es_rc.clone();
    let on_error = Closure::<dyn FnMut()>::new(move || {
        let ready_state = es_for_error.ready_state();
        conn.write().sse_connected = false;
        if ready_state == 2 {
            // CLOSED — browser gave up, we need to reconnect manually
            es_for_error.close();
            schedule_reconnect(ctx);
        }
    });
    es_rc.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();

    // Register event listeners for all 9 event types
    register_event(&es_rc, "agent.spawned", move |data: &str| {
        if let Ok(SseEvent::AgentSpawned { id, parent_id, title, role }) = serde_json::from_str::<SseEvent>(data) {
            let mut g = graph.write();

            // Check if this agent was canvas-placed under a local-* ID (race: SSE
            // arrives before the HTTP response triggers replace_node_id). Match by
            // title to correlate the local placeholder with the server UUID.
            let local_match = g.nodes.iter()
                .find(|(k, n)| k.starts_with("local-") && n.title == title)
                .map(|(k, _)| k.clone());

            if let Some(local_id) = local_match {
                // Swap local-* → UUID in-place, preserving user's drop position
                if let Some(mut existing) = g.nodes.remove(&local_id) {
                    existing.id = id.clone();
                    g.nodes.insert(id.clone(), existing);
                }
                // Update connections referencing the old local ID
                for conn in &mut g.connections {
                    if conn.from_node == local_id { conn.from_node = id.clone(); }
                    if conn.to_node == local_id { conn.to_node = id.clone(); }
                }
                drop(g);
                // Move the position under the new id
                {
                    let mut pos_w = positions.write();
                    if let Some(pos) = pos_w.positions.remove(&local_id) {
                        pos_w.positions.insert(id.clone(), pos);
                    }
                }
                // Update UI state references
                let mut ui_w = ui.write();
                if ui_w.selected_node.as_deref() == Some(&local_id) {
                    ui_w.selected_node = Some(id.clone());
                }
                if ui_w.pinned_cards.remove(&local_id) {
                    ui_w.pinned_cards.insert(id.clone());
                }
                if let Some(pos) = ui_w.card_positions.remove(&local_id) {
                    ui_w.card_positions.insert(id.clone(), pos);
                }
                if let Some(size) = ui_w.card_sizes.remove(&local_id) {
                    ui_w.card_sizes.insert(id.clone(), size);
                }
                if let Some(z) = ui_w.card_z_indices.remove(&local_id) {
                    ui_w.card_z_indices.insert(id.clone(), z);
                }
                if let Some(tab) = ui_w.card_tabs.remove(&local_id) {
                    ui_w.card_tabs.insert(id.clone(), tab);
                }
            } else {
                let node = AgentNode::new(id.clone(), title, role, parent_id.clone());

                // Spawn near parent (or centroid if no parent) with a small random offset
                let hash = id.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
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

                if let Some(ref pid) = parent_id {
                    g.ensure_edge(pid.clone(), id.clone());
                }
                // Skip insert if node already exists (e.g. replace_node_id already
                // ran before SSE arrived). Preserves user's position and state.
                let inserted = !g.nodes.contains_key(&id);
                g.nodes.entry(id.clone()).or_insert(node);
                drop(g);
                if inserted {
                    positions.write().insert(
                        id,
                        crate::models::Position::at(spawn_x, spawn_y),
                    );
                }
            }
            sim.write().running = true;
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.terminated", move |data: &str| {
        if let Ok(SseEvent::AgentTerminated { id, .. }) = serde_json::from_str::<SseEvent>(data) {
            let mut g = graph.write();
            let ws_to_cleanup = if let Some(node) = g.nodes.get_mut(&id) {
                let ws = node.workstream.take();
                node.status = AgentStatus::Terminated;
                ws
            } else {
                None
            };
            drop(g);

            // Clean up workstream count
            if let Some(ws_id) = ws_to_cleanup {
                let mut ws = workstreams.write();
                if let Some(info) = ws.workstreams.get_mut(&ws_id) {
                    info.agent_count = info.agent_count.saturating_sub(1);
                    if info.agent_count == 0 {
                        ws.workstreams.remove(&ws_id);
                    }
                }
            }

            // Close card if this agent's card was open
            let mut ui_w = ui.write();
            ui_w.pinned_cards.remove(&id);
            ui_w.card_positions.remove(&id);
            ui_w.card_z_indices.remove(&id);
            if ui_w.selected_node.as_deref() == Some(id.as_str()) {
                ui_w.selected_node = None;
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.workstream_entered", move |data: &str| {
        if let Ok(SseEvent::AgentWorkstreamEntered { id, workstream }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            if let Some(node) = g.nodes.get_mut(&id) {
                node.workstream = Some(workstream.clone());
            }
            drop(g);
            // Update workstream state
            let mut ws = workstreams.write();
            let entry = ws.workstreams.entry(workstream.clone()).or_insert_with(|| {
                WorkstreamInfo {
                    id: workstream.clone(),
                    agent_count: 0,
                    color: workstream_color(&workstream),
                }
            });
            entry.agent_count += 1;
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.workstream_exited", move |data: &str| {
        if let Ok(SseEvent::AgentWorkstreamExited { id, workstream }) =
            serde_json::from_str::<SseEvent>(data)
        {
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
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "message.sent", move |data: &str| {
        if let Ok(SseEvent::MessageSent { id, sender, to, msg_type, payload, created_at, workstream: _, attachments }) =
            serde_json::from_str::<SseEvent>(data)
        {
            // Push to inbox buffer for the target agent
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
            stream.new_messages.push((to.clone(), inbox_msg));
            if stream.new_messages.len() > INBOX_BUFFER_HIGH {
                stream.new_messages.drain(..INBOX_BUFFER_LOW);
            }
            drop(stream);

            // System and human-user messages: count on target but skip
            // edge + particle. Human users have no graph node — they
            // appear as cursors/bubbles, not nodes.
            if sender.kind == "system" || sender.kind == "user" {
                if let Some(target) = graph.write().nodes.get_mut(&to) {
                    target.inbox_count += 1;
                }
                update_timestamp(&mut conn);
                return;
            }

            // Agent-to-agent: create edge + particle
            let from_id = sender.id.unwrap_or_default();

            let parsed_type = crate::models::MessageType::parse(&msg_type);
            let color = crate::helpers::color::message_type_color(&parsed_type).to_string();

            let mut g = graph.write();
            let edge = g.ensure_edge(from_id.clone(), to.clone());
            edge.message_count += 1;
            edge.last_message_at = Some(js_sys::Date::now() / 1000.0);
            if let Some(target) = g.nodes.get_mut(&to) {
                target.inbox_count += 1;
            }
            drop(g);

            // Spawn particle — but skip when the tab is hidden. Events queue
            // up on the SSE side and all fire through when the tab refocuses;
            // without this skip, the user sees a flurry of particles all at
            // once. State is already updated above; only the decorative
            // animation is suppressed. Cap the buffer either way.
            let tab_hidden = web_sys::window()
                .and_then(|w| w.document())
                .map(|d| d.hidden())
                .unwrap_or(false);
            if !tab_hidden {
                let mut pw = particles.write();
                pw.particles.push(ActiveParticle::new(from_id, to, color));
                let len = pw.particles.len();
                if len > crate::models::PARTICLE_CAP_HIGH {
                    pw.particles.drain(..len - crate::models::PARTICLE_CAP_LOW);
                }
                drop(pw);
            }

            sim.write().running = true;
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "message.processed", move |data: &str| {
        if let Ok(SseEvent::MessageProcessed { id, agent_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            if let Some(node) = g.nodes.get_mut(&agent_id) {
                node.inbox_count = node.inbox_count.saturating_sub(1);
            }
            drop(g);

            let mut stream = inbox_stream.write();
            stream.processed_ids.push((agent_id, id));
            if stream.processed_ids.len() > INBOX_BUFFER_HIGH {
                stream.processed_ids.drain(..INBOX_BUFFER_LOW);
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "callback.created", move |data: &str| {
        if let Ok(SseEvent::CallbackCreated { id, from, to }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            if let Some(edge) = g.find_edge_mut(&from, &to) {
                edge.pending_callbacks.insert(id);
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "callback.fulfilled", move |data: &str| {
        if let Ok(SseEvent::CallbackFulfilled { id }) = serde_json::from_str::<SseEvent>(data) {
            let mut g = graph.write();
            for edge in g.edges.values_mut() {
                edge.pending_callbacks.remove(&id);
            }
            drop(g);
            // Also clear any pending ask_user question with this callback_id
            ask_user.write().pending.retain(|q| q.callback_id != id);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "callback.failed", move |data: &str| {
        if let Ok(SseEvent::CallbackFailed { id, .. }) = serde_json::from_str::<SseEvent>(data) {
            let mut g = graph.write();
            for edge in g.edges.values_mut() {
                edge.pending_callbacks.remove(&id);
            }
            drop(g);
            ask_user.write().pending.retain(|q| q.callback_id != id);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.ask_user", move |data: &str| {
        if let Ok(SseEvent::AgentAskUser { agent_id, agent_title, callback_id, question, options, target_user }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let now = js_sys::Date::now() / 1000.0;
            let q = PendingQuestion {
                agent_id,
                agent_title,
                callback_id,
                question,
                options,
                target_user,
                created_at: now,
            };
            ask_user.write().pending.push(q);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.status_changed", move |data: &str| {
        if let Ok(SseEvent::AgentStatusChanged { id, status }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let new_status = match status.as_str() {
                "executing" => AgentStatus::Executing,
                "idle" => AgentStatus::Idle,
                _ => AgentStatus::Idle,
            };
            let mut g = graph.write();
            if let Some(node) = g.nodes.get_mut(&id) {
                // Clear interrupted only when agent resumes work — the
                // idle transition after interruption should keep the indicator
                // visible until the agent picks up the priority message.
                if new_status == AgentStatus::Executing {
                    node.interrupted = false;
                }
                node.status = new_status;
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.history_updated", move |data: &str| {
        if let Ok(SseEvent::AgentHistoryUpdated { agent_id, entry }) =
            serde_json::from_str::<SseEvent>(data)
        {
            // Aggregate any file markers into the global FilesState before
            // the entry is drained into the (possibly unmounted) card.
            let file_refs = crate::helpers::files::parse_file_refs(&entry, &agent_id);
            if !file_refs.is_empty() {
                let mut fs = files.write();
                for fr in file_refs {
                    fs.insert_unique(fr);
                }
            }
            history_stream.write().push(agent_id, entry);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "workstream.dissolved", move |data: &str| {
        if let Ok(SseEvent::WorkstreamDissolved { workstream }) =
            serde_json::from_str::<SseEvent>(data)
        {
            workstreams.write().workstreams.remove(&workstream);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.compaction_started", move |data: &str| {
        if let Ok(SseEvent::AgentCompactionStarted { agent_id, .. }) =
            serde_json::from_str::<SseEvent>(data)
        {
            if let Some(node) = graph.write().nodes.get_mut(&agent_id) {
                node.compacting = true;
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.compaction_completed", move |data: &str| {
        if let Ok(SseEvent::AgentCompactionCompleted { agent_id, .. }) =
            serde_json::from_str::<SseEvent>(data)
        {
            if let Some(node) = graph.write().nodes.get_mut(&agent_id) {
                node.compacting = false;
            }
            // AMS has rewritten this agent's history (N entries → 1 summary row).
            // Invalidate our cached view so the active `HistoryView` re-fetches
            // and the stale pre-compaction entries don't merge back via the
            // SSE buffer.
            history_stream.write().invalidate(&agent_id);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.interrupted", move |data: &str| {
        if let Ok(SseEvent::AgentInterrupted { id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            if let Some(node) = graph.write().nodes.get_mut(&id) {
                node.interrupted = true;
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.stream_chunk", move |data: &str| {
        if let Ok(SseEvent::AgentStreamChunk { agent_id, content }) =
            serde_json::from_str::<SseEvent>(data)
        {
            streaming
                .write()
                .streams
                .entry(agent_id)
                .or_default()
                .push_str(&content);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.stream_end", move |data: &str| {
        if let Ok(SseEvent::AgentStreamEnd { agent_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            streaming.write().streams.remove(&agent_id);
        }
        update_timestamp(&mut conn);
    });

    // --- Effect events ---

    register_event(&es_rc, "effect.created", move |data: &str| {
        if let Ok(SseEvent::EffectCreated { id, node_type, title, config, discoverable }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            let inserted = !g.effects.contains_key(&id);
            g.effects.entry(id.clone()).or_insert_with(|| {
                let mut effect = EffectNode::new(id.clone(), title);
                effect.node_type = node_type;
                effect.config = config_from_json(&config);
                effect.discoverable = discoverable;
                effect
            });
            drop(g);
            if inserted {
                let (x, y) = crate::net::api::initial_position_for(&id);
                positions.write().insert(id, crate::models::Position::at(x, y));
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "effect.updated", move |data: &str| {
        if let Ok(SseEvent::EffectUpdated { id, title, config, discoverable }) =
            serde_json::from_str::<SseEvent>(data)
        {
            if let Some(effect) = graph.write().effects.get_mut(&id) {
                if let Some(t) = title {
                    effect.title = t;
                }
                if let Some(c) = config {
                    effect.config = config_from_json(&c);
                }
                if let Some(d) = discoverable {
                    effect.discoverable = d;
                }
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "effect.deleted", move |data: &str| {
        if let Ok(SseEvent::EffectDeleted { id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            g.effects.remove(&id);
            g.connections.retain(|c| c.from_node != id && c.to_node != id);
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.effect_connected", move |data: &str| {
        if let Ok(SseEvent::AgentEffectConnected { agent_id, effect_node_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            let mut g = graph.write();
            let exists = g.connections.iter().any(|c| {
                c.from_node == agent_id && c.from_port == "tool-out"
                    && c.to_node == effect_node_id && c.to_port == "tool-in"
            });
            if !exists {
                let conn_id = format!("conn-sse-{}", g.connections.len() + 1);
                g.connections.push(Connection {
                    id: conn_id,
                    from_node: agent_id,
                    from_port: "tool-out",
                    to_node: effect_node_id,
                    to_port: "tool-in",
                });
            }
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "agent.effect_disconnected", move |data: &str| {
        if let Ok(SseEvent::AgentEffectDisconnected { agent_id, effect_node_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            graph.write().connections.retain(|c| {
                !(c.from_node == agent_id && c.to_node == effect_node_id
                    && c.from_port == "tool-out" && c.to_port == "tool-in")
            });
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "github.connected", move |data: &str| {
        if let Ok(SseEvent::GithubConnected { github_login, by_user_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            // Show toast immediately with whatever we can resolve
            let who = resolve_actor(&by_user_id, &current_user, &users);
            toasts.write().push(
                ToastKind::Success,
                format!("{who} connected GitHub as @{github_login}"),
            );
            // Refetch status to pick up full profile (name, scopes, connected_by)
            let mut ga = github_auth;
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(state) = crate::net::api::fetch_github_status().await {
                    ga.set(state);
                }
            });
        }
        update_timestamp(&mut conn);
    });

    register_event(&es_rc, "github.disconnected", move |data: &str| {
        if let Ok(SseEvent::GithubDisconnected { by_user_id }) =
            serde_json::from_str::<SseEvent>(data)
        {
            github_auth.set(GithubAuthState::Disconnected);
            let who = resolve_actor(&by_user_id, &current_user, &users);
            toasts.write().push(
                ToastKind::Info,
                format!("{who} disconnected GitHub"),
            );
        }
        update_timestamp(&mut conn);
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

/// Parse an effect config JSON value into HttpEffectConfig.
fn config_from_json(value: &serde_json::Value) -> HttpEffectConfig {
    HttpEffectConfig {
        tool_name: value.get("tool_name").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        tool_description: value.get("tool_description").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        url: value.get("url").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        method: value.get("method").and_then(|v| v.as_str()).unwrap_or("POST").to_string(),
        headers: value.get("headers").map(|v| v.to_string()).unwrap_or_else(|| "{}".to_string()),
        payload_template: value.get("payload_template").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
    }
}

fn register_event(
    es: &web_sys::EventSource,
    event_name: &str,
    handler: impl FnMut(&str) + 'static,
) {
    let handler = std::cell::RefCell::new(handler);
    let closure = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |evt: web_sys::MessageEvent| {
        if let Some(data) = evt.data().as_string() {
            handler.borrow_mut()(&data);
        }
    });
    es.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref())
        .unwrap();
    closure.forget();
}

fn schedule_reconnect(ctx: SseSignals) {
    // conn is Copy — same signal as ctx.conn, extracted for local use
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

        web_sys::console::log_1(
            &format!("[SSE] reconnecting in {delay}ms (attempt {attempts})").into(),
        );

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
