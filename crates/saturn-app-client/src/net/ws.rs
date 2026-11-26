//! WebSocket client for viz-server multiplayer presence.
//!
//! Connects to `ws://<host>:3100/ws`, sends cursor/focus updates, receives
//! remote users' presence data. The browser sends the `__Host-saturn_session`
//! cookie automatically (same-origin).

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::color::user_color;
use crate::models::{
    GraphState, NodePositions, PresenceState, RemoteCursor, SimState, TypingInfo, UiState,
    UsersState,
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
    saturn_app_client::canvas::ws_url(ws_scheme, &host)
}

const BASE_DELAY_MS: u32 = 1_000;
const MAX_BACKOFF_MS: u32 = 30_000;

// Protocol types — must match viz-server's protocol.rs.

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

/// All context signals needed by WebSocket handlers.
#[derive(Clone, Copy)]
pub struct WsSignals {
    pub presence: Signal<PresenceState>,
    pub users: Signal<UsersState>,
    pub graph: Signal<GraphState>,
    pub positions: Signal<NodePositions>,
    pub ui: Signal<UiState>,
    pub sim: Signal<SimState>,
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

/// Broadcast one node placement.
pub fn send_position_update(
    ws: &Signal<Option<web_sys::WebSocket>>,
    node_id: String,
    x: f64,
    y: f64,
    pinned: bool,
) {
    send_message(
        ws,
        &ClientMessage::PositionUpdate {
            node_id,
            x,
            y,
            pinned,
        },
    );
}

/// Broadcast many placements sharing one `pinned` flag.
pub fn send_positions(
    ws: &Signal<Option<web_sys::WebSocket>>,
    moved: impl IntoIterator<Item = (String, f64, f64)>,
    pinned: bool,
) {
    for (node_id, x, y) in moved {
        send_position_update(ws, node_id, x, y, pinned);
    }
}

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
        sim,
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
                handle_message(msg, presence, users, graph, positions, ui, sim);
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
    mut sim: Signal<SimState>,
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
            let dragging = ui.peek().dragging_node.clone();
            let (first_welcome, any_uncovered) = {
                let g = graph.read();
                let mut pos_w = positions.write();
                let first = !pos_w.seeded;
                let covered = apply_welcome_positions(
                    &mut pos_w,
                    server_positions,
                    |id| g.nodes.contains_key(id),
                    dragging.as_deref(),
                );
                let uncovered = first
                    && should_wake_sim_after_welcome(g.nodes.keys().map(String::as_str), &covered);
                (first, uncovered)
            };
            // A restored layout is settled by definition: run the sim only to
            // relax uncovered ring-seeded nodes, never against the snapshot.
            if first_welcome {
                let running = sim_running_after_welcome(
                    any_uncovered,
                    dragging.is_some(),
                    sim.peek().running,
                );
                if sim.peek().running != running {
                    sim.write().running = running;
                }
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
            // Drop rebroadcast of our own move — a late self-echo would overwrite
            // the sim's post-drag-release position with stale coords.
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
            // upsert_xy (not snap_xy): mid-session remote drags keep local
            // sim velocity so neighbors settle instead of freezing.
            pos_w.upsert_xy(node_id.clone(), x, y);
            if let Some(entry) = pos_w.positions.get_mut(&node_id) {
                // Mirror the sender's local pinned state: pinned during live-drag so
                // observers' sims don't fight, unpinned on release to resume normal forces.
                entry.pinned = pinned;
            }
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

/// Restore the saved layout from a Welcome snapshot. First Welcome only —
/// reconnects land after sim drift and re-applying would snap nodes back.
/// snap_xy (not upsert_xy) so ring-era velocity dies with the snap. `seeded`
/// closes unconditionally: the first Welcome is the only restore chance
/// (connect_ws runs after the graph fetch, so the graph is already populated),
/// and an open gate would let a reconnect Welcome snap back the raw seed
/// coords broadcast mid-session. `authoritative` always flips so GraphLayer
/// renders and auto-fit can fire. Returns the in-graph ids the snapshot
/// covered (empty on reconnects) for the caller's sim-wake decision.
fn apply_welcome_positions(
    pos_w: &mut NodePositions,
    server_positions: Vec<Position>,
    in_graph: impl Fn(&str) -> bool,
    dragging: Option<&str>,
) -> HashSet<String> {
    let seeded = pos_w.seeded;
    let mut covered = HashSet::new();
    for pos in server_positions {
        let node_in_graph = in_graph(&pos.node_id);
        let is_dragging = dragging == Some(pos.node_id.as_str());
        if should_apply_welcome_position(seeded, node_in_graph, is_dragging) {
            pos_w.snap_xy(pos.node_id.clone(), pos.x, pos.y);
        }
        // A drag-skipped node is still covered: it has a stored position and
        // needs no ring-relax wake.
        if !seeded && node_in_graph {
            covered.insert(pos.node_id);
        }
    }
    pos_w.seeded = true;
    pos_w.authoritative = true;
    covered
}

/// True when some in-graph node got no stored position from the snapshot —
/// it sits on a local ring seed and needs the sim to relax it.
fn should_wake_sim_after_welcome<'a>(
    graph_ids: impl IntoIterator<Item = &'a str>,
    covered: &HashSet<String>,
) -> bool {
    graph_ids.into_iter().any(|id| !covered.contains(id))
}

/// Sim `running` after the first Welcome. A restored layout is settled by
/// definition — run only to relax uncovered ring-seeded nodes, and never
/// clear a live drag's wake.
fn sim_running_after_welcome(any_uncovered: bool, dragging: bool, was_running: bool) -> bool {
    any_uncovered || (dragging && was_running)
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

    fn wire(node_id: &str, x: f64, y: f64) -> Position {
        Position {
            node_id: node_id.into(),
            x,
            y,
        }
    }

    fn moving(x: f64, y: f64) -> crate::models::Position {
        crate::models::Position {
            x,
            y,
            vx: 3.0,
            vy: -2.0,
            ..Default::default()
        }
    }

    #[test]
    fn welcome_seeds_only_on_first_connect() {
        assert!(should_apply_welcome_position(false, true, false));
        assert!(!should_apply_welcome_position(true, true, false));
    }

    #[test]
    fn first_welcome_snaps_layout_and_zeroes_velocity() {
        let mut np = NodePositions::default();
        np.insert("a".into(), moving(1.0, 2.0));
        apply_welcome_positions(&mut np, vec![wire("a", 10.0, 20.0)], |_| true, None);
        let p = &np.positions["a"];
        assert_eq!((p.x, p.y), (10.0, 20.0));
        // Reverting the apply to upsert_xy keeps ring-era velocity — fails here.
        assert_eq!((p.vx, p.vy), (0.0, 0.0));
        assert!(np.seeded);
        assert!(np.authoritative);
    }

    #[test]
    fn reconnect_welcome_applies_nothing() {
        let mut np = NodePositions {
            seeded: true,
            ..Default::default()
        };
        np.insert("a".into(), moving(1.0, 2.0));
        let covered = apply_welcome_positions(&mut np, vec![wire("a", 10.0, 20.0)], |_| true, None);
        assert_eq!(np.xy("a"), Some((1.0, 2.0)));
        assert!(covered.is_empty());
        assert!(np.seeded);
        assert!(np.authoritative);
    }

    #[test]
    fn zero_agent_boot_reconnect_does_not_snap_to_seed_coords() {
        // First Welcome on a zero-agent boot: nothing to restore, gate closes.
        let mut np = NodePositions::default();
        apply_welcome_positions(&mut np, vec![], |_| false, None);
        assert!(np.seeded);
        assert!(np.authoritative);

        // Agents spawned mid-session broadcast raw seed coords, then sim-drift;
        // the reconnect Welcome must not rubber-band them back to the seeds.
        np.insert("a".into(), moving(100.0, 200.0));
        apply_welcome_positions(&mut np, vec![wire("a", 10.0, 20.0)], |_| true, None);
        assert_eq!(np.xy("a"), Some((100.0, 200.0)));
    }

    #[test]
    fn empty_snapshot_on_populated_graph_closes_seed_gate() {
        // Fresh layout: nothing to restore, ever — leaving the gate open would
        // let a reconnect Welcome snap back seeds broadcast mid-session.
        let mut np = NodePositions::default();
        apply_welcome_positions(&mut np, vec![], |_| true, None);
        assert!(np.seeded);
        assert!(np.authoritative);
    }

    #[test]
    fn reconnect_after_empty_first_welcome_does_not_snap() {
        let mut np = NodePositions::default();
        apply_welcome_positions(&mut np, vec![], |_| true, None);
        np.insert("a".into(), moving(100.0, 200.0));
        apply_welcome_positions(&mut np, vec![wire("a", 10.0, 20.0)], |_| true, None);
        assert_eq!(np.xy("a"), Some((100.0, 200.0)));
    }

    #[test]
    fn stale_terminated_rows_do_not_hold_gate_open() {
        // The server snapshot keeps rows for terminated agents the graph API
        // excludes; those must not keep the gate open past the first Welcome.
        let mut np = NodePositions::default();
        np.insert("live".into(), moving(1.0, 2.0));
        let covered = apply_welcome_positions(
            &mut np,
            vec![wire("dead", 5.0, 6.0), wire("live", 10.0, 20.0)],
            |id| id == "live",
            None,
        );
        assert_eq!(np.xy("live"), Some((10.0, 20.0)));
        assert!(!np.positions.contains_key("dead"));
        // Coverage counts in-graph rows only; stale rows don't mask a wake.
        assert_eq!(covered, HashSet::from(["live".to_string()]));
        assert!(np.seeded);
    }

    #[test]
    fn welcome_skips_dragged_node_but_applies_the_rest() {
        let mut np = NodePositions::default();
        np.insert("a".into(), moving(1.0, 2.0));
        np.insert("b".into(), moving(3.0, 4.0));
        let covered = apply_welcome_positions(
            &mut np,
            vec![wire("a", 10.0, 20.0), wire("b", 30.0, 40.0)],
            |_| true,
            Some("a"),
        );
        // Live drag wins over the snapshot for the dragged node only.
        assert_eq!(np.xy("a"), Some((1.0, 2.0)));
        assert_eq!(np.xy("b"), Some((30.0, 40.0)));
        // The dragged node still counts as covered — it needs no relax wake.
        assert_eq!(covered, HashSet::from(["a".to_string(), "b".to_string()]));
        assert!(np.seeded);
    }

    #[test]
    fn full_coverage_keeps_sim_asleep_after_welcome() {
        let covered = HashSet::from(["a".to_string(), "b".to_string()]);
        assert!(!should_wake_sim_after_welcome(["a", "b"], &covered));
    }

    #[test]
    fn partial_coverage_wakes_sim_after_welcome() {
        let covered = HashSet::from(["a".to_string()]);
        assert!(should_wake_sim_after_welcome(["a", "b"], &covered));
    }

    #[test]
    fn empty_graph_never_wakes_sim_after_welcome() {
        assert!(!should_wake_sim_after_welcome(
            std::iter::empty(),
            &HashSet::new()
        ));
    }

    #[test]
    fn restored_layout_stops_a_fallback_woken_sim() {
        // Full coverage: the restored layout is settled; the 1.5s-fallback
        // wake must not keep pulling satellites toward their hubs.
        assert!(!sim_running_after_welcome(false, false, true));
        assert!(!sim_running_after_welcome(false, false, false));
    }

    #[test]
    fn uncovered_nodes_wake_sim_after_welcome() {
        assert!(sim_running_after_welcome(true, false, false));
        assert!(sim_running_after_welcome(true, true, true));
    }

    #[test]
    fn live_drag_wake_survives_welcome() {
        assert!(sim_running_after_welcome(false, true, true));
        // Dragging with the sim asleep stays asleep — the next move wakes it.
        assert!(!sim_running_after_welcome(false, true, false));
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
        // Mirrors schedule_reconnect's shared-cell bump: each close reads the
        // current count for its delay then increments, so backoff grows instead of pinning.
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
