//! WebSocket client for viz-server multiplayer presence.
//!
//! Connects to `ws://<host>:3100/ws`, sends cursor/focus updates, receives
//! remote users' presence data. The browser sends the `saturn_session` cookie
//! automatically (same-origin).

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::color::user_color;
use crate::models::{
    GraphState, NodePositions, PresenceState, RemoteCursor, TypingInfo, UiState, UsersState,
};

/// Derive the viz-server WebSocket URL from the current page location.
/// In dev (localhost:8080 via dx serve), falls back to ws://localhost:3100/ws.
/// Behind a reverse proxy (Caddy/ngrok), uses the proxy's host with /ws path.
fn viz_ws_url() -> String {
    let window = web_sys::window().unwrap();
    let location = window.location();
    let host = location.host().unwrap_or_default();
    let protocol = location.protocol().unwrap_or_default();
    let ws_scheme = if protocol == "https:" { "wss:" } else { "ws:" };
    format!("{ws_scheme}//{host}/ws")
}

const BASE_DELAY_MS: u32 = 1_000;
const MAX_BACKOFF_MS: u32 = 30_000;

// ── Protocol types (must match viz-server's protocol.rs) ─────────────

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Cursor {
        x: f64,
        y: f64,
    },
    Focus {
        agent_id: Option<String>,
    },
    Typing {
        agent_id: String,
    },
    PositionUpdate {
        node_id: String,
        x: f64,
        y: f64,
        pinned: bool,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Welcome {
        user_id: String,
        positions: Vec<Position>,
        users: Vec<ConnectedUser>,
    },
    UserJoined {
        user_id: String,
    },
    UserLeft {
        user_id: String,
    },
    Cursor {
        user_id: String,
        x: f64,
        y: f64,
    },
    Focus {
        user_id: String,
        agent_id: Option<String>,
    },
    Typing {
        user_id: String,
        agent_id: String,
    },
    PositionUpdate {
        user_id: String,
        node_id: String,
        x: f64,
        y: f64,
        #[serde(default)]
        pinned: bool,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Position {
    node_id: String,
    x: f64,
    y: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct ConnectedUser {
    user_id: String,
}

// ── Public API ───────────────────────────────────────────────────────

/// All context signals needed by WebSocket handlers.
#[derive(Clone, Copy)]
pub struct WsSignals {
    pub presence: Signal<PresenceState>,
    pub users: Signal<UsersState>,
    pub graph: Signal<GraphState>,
    pub positions: Signal<NodePositions>,
    pub ui: Signal<UiState>,
}

/// Open a WebSocket connection to viz-server. Handles reconnection with
/// exponential backoff. Writes the live socket into `ws_signal` so other
/// components can send messages.
pub fn connect_ws(ctx: WsSignals, ws_signal: Signal<Option<web_sys::WebSocket>>) {
    do_connect(ctx, ws_signal, Rc::new(Cell::new(0)));
}

/// Exponential backoff delay for the Nth reconnect attempt (0-indexed),
/// matching the SSE path: 1s, 2s, 4s, … capped at `MAX_BACKOFF_MS`.
fn backoff_delay(retry_count: u32) -> u32 {
    BASE_DELAY_MS
        .saturating_mul(2u32.saturating_pow(retry_count))
        .min(MAX_BACKOFF_MS)
}

/// Send a `ClientMessage` over the WebSocket. No-op if not connected.
pub fn send_message(ws: &Signal<Option<web_sys::WebSocket>>, msg: &ClientMessage) {
    if let Some(ref socket) = *ws.peek() {
        if socket.ready_state() == web_sys::WebSocket::OPEN {
            if let Ok(json) = serde_json::to_string(msg) {
                let _ = socket.send_with_str(&json);
            }
        }
    }
}

// ── Internal ─────────────────────────────────────────────────────────

fn do_connect(
    ctx: WsSignals,
    mut ws_signal: Signal<Option<web_sys::WebSocket>>,
    retry: Rc<Cell<u32>>,
) {
    let WsSignals {
        mut presence,
        users,
        graph,
        positions,
        ui,
    } = ctx;

    let url = viz_ws_url();
    let ws = match web_sys::WebSocket::new(&url) {
        Ok(ws) => ws,
        Err(_) => {
            web_sys::console::warn_1(&"[ws] failed to create WebSocket".into());
            schedule_reconnect(ctx, ws_signal, retry);
            return;
        }
    };

    // onopen
    {
        let retry = retry.clone();
        let onopen = Closure::<dyn FnMut()>::new(move || {
            web_sys::console::log_1(&"[ws] connected".into());
            // Connection established — reset backoff so a later single drop
            // retries fast; only sustained flapping grows the delay.
            retry.set(0);
            presence.write().connected = true;
        });
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        onopen.forget();
    }

    // onmessage
    {
        let onmessage =
            Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |evt: web_sys::MessageEvent| {
                let Some(text) = evt.data().as_string() else {
                    return;
                };
                let Ok(msg) = serde_json::from_str::<ServerMessage>(&text) else {
                    return;
                };
                handle_message(msg, presence, users, graph, positions, ui);
            });
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        onmessage.forget();
    }

    // onclose
    {
        let retry = retry.clone();
        let onclose = Closure::<dyn FnMut()>::new(move || {
            web_sys::console::log_1(&"[ws] disconnected".into());
            presence.write().connected = false;
            ws_signal.set(None);
            schedule_reconnect(ctx, ws_signal, retry.clone());
        });
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
        onclose.forget();
    }

    // onerror
    {
        let onerror = Closure::<dyn FnMut()>::new(move || {
            // onclose fires after onerror, so reconnect happens there
        });
        ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));
        onerror.forget();
    }

    ws_signal.set(Some(ws));
}

fn handle_message(
    msg: ServerMessage,
    mut presence: Signal<PresenceState>,
    users: Signal<UsersState>,
    graph: Signal<GraphState>,
    mut positions: Signal<NodePositions>,
    ui: Signal<UiState>,
) {
    match msg {
        ServerMessage::Welcome {
            user_id,
            users: connected,
            positions: server_positions,
        } => {
            // Remember our own id so the PositionUpdate arm can drop the
            // server's rebroadcast of our own moves.
            presence.write().local_user_id = Some(user_id);
            // Apply server-persisted positions only on the FIRST Welcome.
            // The WS flaps periodically; on each reconnect a fresh Welcome
            // re-arrives, but by then the sim has drifted unpinned nodes —
            // re-applying would snap them back to their stored drop points
            // (the reconnect rubber-band). `seeded` gates this to once.
            // Flip `authoritative` every time so GraphLayer renders and
            // auto-fit can fire (first-time users with no saved positions
            // still flip the flag — seeded ring positions become canonical).
            {
                let g = graph.read();
                let dragging = ui.peek().dragging_node.clone();
                let mut pos_w = positions.write();
                let seeded = pos_w.seeded;
                // The WS Welcome and the SSE agent.spawned burst race; a first
                // Welcome can land before any node exists, so every saved
                // position is skipped (node_in_graph=false). Only mark `seeded`
                // once we've actually applied a position — otherwise the gate
                // would burn on an empty graph and, since reconnect Welcomes no
                // longer re-apply, the user's saved layout would never restore.
                // An empty `server_positions` (no saved layout) leaves `seeded`
                // false harmlessly; there is nothing to rubber-band.
                let mut applied_any = false;
                for pos in server_positions {
                    let in_graph = g.nodes.contains_key(&pos.node_id);
                    let is_dragging = dragging.as_deref() == Some(pos.node_id.as_str());
                    if should_apply_welcome_position(seeded, in_graph, is_dragging) {
                        pos_w.upsert_xy(pos.node_id, pos.x, pos.y);
                        applied_any = true;
                    }
                }
                pos_w.seeded = seeded || applied_any;
                pos_w.authoritative = true;
            }
            let has_unknown = connected
                .iter()
                .any(|cu| !users.peek().users.contains_key(&cu.user_id));
            let mut p = presence.write();
            p.cursors.clear();
            for cu in connected {
                let (name, color) = resolve_user(&cu.user_id, &users);
                p.cursors.insert(
                    cu.user_id.clone(),
                    RemoteCursor {
                        user_id: cu.user_id,
                        display_name: name,
                        color,
                        world_x: 0.0,
                        world_y: 0.0,
                        focused_agent: None,
                        last_update: js_sys::Date::now(),
                    },
                );
            }
            drop(p);
            // If any connected users weren't in our registry, refresh and patch.
            if has_unknown {
                let mut users = users;
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(user_list) = crate::net::api::fetch_users().await {
                        let mut us = users.write();
                        for u in &user_list {
                            us.users.insert(u.id.clone(), u.clone());
                        }
                        drop(us);
                        // Patch cursor display names
                        let mut p = presence.write();
                        for u in &user_list {
                            if let Some(cursor) = p.cursors.get_mut(&u.id) {
                                cursor.display_name = u.display_name.clone();
                            }
                        }
                    }
                });
            }
        }
        ServerMessage::UserJoined { user_id } => {
            let unknown = !users.peek().users.contains_key(&user_id);
            let (name, color) = resolve_user(&user_id, &users);
            presence.write().cursors.insert(
                user_id.clone(),
                RemoteCursor {
                    user_id: user_id.clone(),
                    display_name: name,
                    color,
                    world_x: 0.0,
                    world_y: 0.0,
                    focused_agent: None,
                    last_update: js_sys::Date::now(),
                },
            );
            // User wasn't in our registry (logged in after our bootstrap).
            // Re-fetch the user list and patch the cursor's display_name.
            if unknown {
                let uid = user_id;
                let mut users = users;
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(user_list) = crate::net::api::fetch_users().await {
                        let mut us = users.write();
                        for u in &user_list {
                            us.users.insert(u.id.clone(), u.clone());
                        }
                        // Patch the cursor now that we have the name
                        if let Some(u) = user_list.iter().find(|u| u.id == uid) {
                            let mut p = presence.write();
                            if let Some(cursor) = p.cursors.get_mut(&uid) {
                                cursor.display_name = u.display_name.clone();
                            }
                        }
                    }
                });
            }
        }
        ServerMessage::UserLeft { user_id } => {
            presence.write().cursors.remove(&user_id);
        }
        ServerMessage::Cursor { user_id, x, y } => {
            let mut p = presence.write();
            if let Some(cursor) = p.cursors.get_mut(&user_id) {
                cursor.world_x = x;
                cursor.world_y = y;
                cursor.last_update = js_sys::Date::now();
            }
        }
        ServerMessage::Focus { user_id, agent_id } => {
            let mut p = presence.write();
            if let Some(cursor) = p.cursors.get_mut(&user_id) {
                cursor.focused_agent = agent_id;
                cursor.last_update = js_sys::Date::now();
            }
        }
        ServerMessage::Typing { user_id, agent_id } => {
            let (name, color) = resolve_user(&user_id, &users);
            let expires_at = js_sys::Date::now() + 3000.0;
            presence
                .write()
                .typing
                .entry(agent_id.clone())
                .or_default()
                .insert(
                    user_id,
                    TypingInfo {
                        display_name: name,
                        color,
                        expires_at,
                    },
                );
            // Schedule cleanup after expiry to trigger re-render
            let cb = Closure::once(move || {
                let now = js_sys::Date::now();
                let mut p = presence.write();
                if let Some(users_map) = p.typing.get_mut(&agent_id) {
                    users_map.retain(|_, info| info.expires_at > now);
                    if users_map.is_empty() {
                        p.typing.remove(&agent_id);
                    }
                }
            });
            let _ = web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(
                    cb.as_ref().unchecked_ref(),
                    3100,
                );
            cb.forget();
        }
        ServerMessage::PositionUpdate {
            user_id,
            node_id,
            x,
            y,
            pinned,
        } => {
            // Drop the server's rebroadcast of our own move. After drag-release
            // the sim advances the node; a late self-echo round-trip would
            // overwrite that with the stale release coordinates.
            if is_self_echo(presence.peek().local_user_id.as_deref(), &user_id) {
                return;
            }
            // Skip if we're currently dragging this node — our own echoed
            // updates from the server are stale and would fight the live drag.
            if ui.peek().dragging_node.as_deref() == Some(node_id.as_str()) {
                return;
            }
            let g = graph.read();
            let is_agent = g.nodes.contains_key(&node_id);
            drop(g);
            if !is_agent {
                return;
            }
            let mut pos_w = positions.write();
            let entry = pos_w.positions.entry(node_id).or_default();
            entry.x = x;
            entry.y = y;
            // Mirror the sender's local pinned state. During live-drag the
            // sender pins so observers' sims don't fight; on release the
            // sender unpins so observers' sims resume normal forces.
            entry.pinned = pinned;
        }
        ServerMessage::Unknown => {}
    }
}

/// First-Welcome seed decision: apply a server position only when we haven't
/// seeded yet, the node still exists in the graph, and the user isn't actively
/// dragging it. Reconnect Welcomes (seeded already true) apply nothing.
fn should_apply_welcome_position(seeded: bool, node_in_graph: bool, is_dragging: bool) -> bool {
    !seeded && node_in_graph && !is_dragging
}

/// Replays the first-Welcome seed loop over `positions` (each entry is
/// `(node_in_graph, is_dragging)`) and returns `(applied_count, new_seeded)`.
/// `seeded` only flips once at least one position applied, so a Welcome that
/// races ahead of the SSE graph build (every node still absent) doesn't burn
/// the gate and lose the user's saved layout. Mirrors the arm in
/// `handle_message`'s Welcome branch.
#[cfg(test)]
fn welcome_seed_outcome(seeded: bool, positions: &[(bool, bool)]) -> (usize, bool) {
    let applied = positions
        .iter()
        .filter(|&&(in_graph, is_dragging)| {
            should_apply_welcome_position(seeded, in_graph, is_dragging)
        })
        .count();
    (applied, seeded || applied > 0)
}

/// True when an inbound `PositionUpdate` is the server rebroadcasting our own
/// move back to us (sender id equals our local id).
fn is_self_echo(local_user_id: Option<&str>, sender_id: &str) -> bool {
    local_user_id == Some(sender_id)
}

fn resolve_user(user_id: &str, users: &Signal<UsersState>) -> (String, String) {
    let name = users
        .peek()
        .users
        .get(user_id)
        .map(|u| u.display_name.clone())
        .unwrap_or_else(|| user_id[..8.min(user_id.len())].to_string());
    let color = user_color(user_id).to_string();
    (name, color)
}

fn schedule_reconnect(
    ctx: WsSignals,
    ws_signal: Signal<Option<web_sys::WebSocket>>,
    retry: Rc<Cell<u32>>,
) {
    // Backoff grows across consecutive close cycles (reset on a successful
    // open); a flap therefore can't become a tight reconnect storm.
    let delay = backoff_delay(retry.get());
    retry.set(retry.get() + 1);
    let cb = Closure::once(move || {
        do_connect(ctx, ws_signal, retry);
    });
    let _ = web_sys::window()
        .unwrap()
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            delay as i32,
        );
    cb.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    // The WS plumbing (closures, set_timeout, signal writes) is integration-
    // only; these cover the extracted pure decisions.

    #[test]
    fn welcome_seeds_only_on_first_connect() {
        // First Welcome: node present, not dragged → apply.
        assert!(should_apply_welcome_position(false, true, false));
        // Reconnect Welcome (already seeded) → never re-apply, even for a
        // live node. This is the rubber-band fix.
        assert!(!should_apply_welcome_position(true, true, false));
    }

    #[test]
    fn welcome_race_does_not_burn_seed_gate_on_empty_graph() {
        // First Welcome wins the race vs the SSE graph build: saved positions
        // exist but no node is in the graph yet → nothing applies, `seeded`
        // must stay false so the next (reconnect) Welcome can still restore.
        let (applied, seeded) = welcome_seed_outcome(false, &[(false, false), (false, false)]);
        assert_eq!(applied, 0);
        assert!(!seeded);

        // The reconnect Welcome now finds the nodes present → applies and seeds.
        let (applied, seeded) = welcome_seed_outcome(false, &[(true, false), (true, false)]);
        assert_eq!(applied, 2);
        assert!(seeded);

        // Once seeded, a later Welcome applies nothing and stays seeded.
        let (applied, seeded) = welcome_seed_outcome(true, &[(true, false)]);
        assert_eq!(applied, 0);
        assert!(seeded);

        // No saved layout at all → empty positions leave `seeded` false (nothing
        // to rubber-band), and the authoritative flip happens regardless.
        let (applied, seeded) = welcome_seed_outcome(false, &[]);
        assert_eq!(applied, 0);
        assert!(!seeded);
    }

    #[test]
    fn welcome_skips_missing_and_dragged_nodes() {
        // Node no longer in graph → skip.
        assert!(!should_apply_welcome_position(false, false, false));
        // Node currently being dragged → skip so the live drag wins.
        assert!(!should_apply_welcome_position(false, true, true));
    }

    #[test]
    fn self_echo_predicate_matches_only_our_own_id() {
        assert!(is_self_echo(Some("me"), "me"));
        assert!(!is_self_echo(Some("me"), "other"));
        // No id learned yet (pre-Welcome) → never treat as self.
        assert!(!is_self_echo(None, "me"));
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff_delay(0), 1_000);
        assert_eq!(backoff_delay(1), 2_000);
        assert_eq!(backoff_delay(2), 4_000);
        assert_eq!(backoff_delay(3), 8_000);
        // Caps at MAX_BACKOFF_MS and never overflows for large counts.
        assert_eq!(backoff_delay(5), 30_000);
        assert_eq!(backoff_delay(100), 30_000);
    }

    #[test]
    fn schedule_increments_retry_across_close_cycles() {
        // Mirrors what schedule_reconnect does to the shared cell: each close
        // reads the current count for its delay, then bumps it. Successive
        // reconnects therefore back off further (1s, 2s, 4s …) instead of
        // pinning at the base delay.
        let retry = Rc::new(Cell::new(0u32));
        let mut delays = Vec::new();
        for _ in 0..4 {
            delays.push(backoff_delay(retry.get()));
            retry.set(retry.get() + 1);
        }
        assert_eq!(delays, vec![1_000, 2_000, 4_000, 8_000]);
        // A successful open resets the cell, so the next drop retries fast.
        retry.set(0);
        assert_eq!(backoff_delay(retry.get()), 1_000);
    }
}
