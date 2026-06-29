use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{extract::ws, extract::WebSocketUpgrade};
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::db::{self, Db};
use crate::protocol::{ClientMessage, ConnectedUser, ServerMessage};
use saturn_app_auth::{extract_session_cookie, SessionSecret, COOKIE_NAME};

const CANVAS_ID: &str = "default";

/// Keepalive cadence for the collab socket. Chosen well under typical proxy
/// idle caps (~100-125s) so an idle but healthy socket is never culled.
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);

/// Drains broadcast traffic to one client's sink, emitting a `Ping` on every
/// idle interval tick. Generic over the sink so the keepalive behavior is
/// unit-testable without a live socket. Returns when the sink errors or the
/// broadcast channel closes.
async fn outbound_loop<S, E>(
    mut sink: S,
    mut rx: broadcast::Receiver<ServerMessage>,
    outbound_user_id: Arc<str>,
    ping_interval: Duration,
) where
    S: futures::Sink<ws::Message, Error = E> + Unpin,
{
    let mut ping = tokio::time::interval(ping_interval);
    // The first tick is immediate; consume it so the first ping waits a full
    // interval rather than firing the instant the socket connects.
    ping.tick().await;
    loop {
        tokio::select! {
            recv = rx.recv() => {
                let msg = match recv {
                    Ok(msg) => msg,
                    Err(broadcast::error::RecvError::Closed) => break,
                    // Cursors/typing/positions are eventually consistent — the next
                    // frame supersedes the dropped ones — so a lagged client is
                    // better off skipping ahead than getting disconnected.
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "WS broadcast receiver lagged");
                        continue;
                    }
                };
                let skip = match &msg {
                    ServerMessage::Cursor { user_id, .. }
                    | ServerMessage::Focus { user_id, .. }
                    | ServerMessage::Typing { user_id, .. } => *user_id == outbound_user_id,
                    ServerMessage::UserJoined { user_id } => *user_id == outbound_user_id,
                    _ => false,
                };
                if skip {
                    continue;
                }
                if let Ok(json) = serde_json::to_string(&msg) {
                    if sink.send(ws::Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
            }
            _ = ping.tick() => {
                if sink.send(ws::Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Shared server state accessible from all handlers.
pub struct AppState {
    pub db: Db,
    pub secret: SessionSecret,
    pub sessions: Mutex<HashMap<Uuid, Session>>,
    pub tx: broadcast::Sender<ServerMessage>,
}

pub struct Session {
    pub user_id: Arc<str>,
}

/// Axum handler for `GET /ws`. Verifies the session cookie then upgrades.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let cookie_value = match extract_session_cookie(&headers) {
        Some(v) => v,
        None => {
            tracing::warn!("WS upgrade rejected: no {COOKIE_NAME} cookie");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };

    let user_id = match state.secret.verify(&cookie_value) {
        Some(id) => id,
        None => {
            tracing::warn!("WS upgrade rejected: invalid cookie signature");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };

    tracing::info!(user_id = %user_id, "WS upgrade accepted");
    // Wrap in Arc<str> once: every subsequent broadcast attachment becomes a
    // cheap pointer clone instead of a fresh String allocation. With cursor
    // updates at ~30Hz × N users, this matters.
    let user_id: Arc<str> = Arc::from(user_id);
    ws.on_upgrade(move |socket| handle_socket(socket, user_id, state))
        .into_response()
}

async fn handle_socket(socket: ws::WebSocket, user_id: Arc<str>, state: Arc<AppState>) {
    let conn_id = Uuid::new_v4();

    // Register session
    {
        let mut sessions = state.sessions.lock();
        sessions.insert(
            conn_id,
            Session {
                user_id: user_id.clone(),
            },
        );
    }

    // Build Welcome message
    let positions = {
        let db = state.db.clone();
        tokio::task::spawn_blocking(move || db::get_positions(&db, CANVAS_ID))
            .await
            .unwrap_or_default()
    };
    let users: Vec<ConnectedUser> = {
        let sessions = state.sessions.lock();
        sessions
            .values()
            .map(|s| ConnectedUser {
                user_id: s.user_id.clone(),
            })
            .collect()
    };
    let welcome = ServerMessage::Welcome {
        user_id: user_id.clone(),
        positions,
        users,
    };

    // Broadcast UserJoined to others
    let _ = state.tx.send(ServerMessage::UserJoined {
        user_id: user_id.clone(),
    });

    let (mut ws_tx, mut ws_rx) = socket.split();

    // Send Welcome
    if let Ok(json) = serde_json::to_string(&welcome) {
        let _ = ws_tx.send(ws::Message::Text(json.into())).await;
    }

    // Subscribe to broadcast channel for outbound messages
    let mut rx = state.tx.subscribe();
    let outbound_user_id = user_id.clone();

    // Outbound task: forward broadcast messages to this socket, plus periodic
    // pings so an idle upstream proxy doesn't cull an otherwise-healthy socket.
    let outbound = tokio::spawn(outbound_loop(ws_tx, rx, outbound_user_id, WS_PING_INTERVAL));

    // Inbound: read client messages
    let inbound_state = state.clone();
    let inbound_user_id = user_id.clone();
    while let Some(Ok(msg)) = ws_rx.next().await {
        let text = match msg {
            ws::Message::Text(t) => t,
            ws::Message::Close(_) => break,
            _ => continue,
        };
        let Ok(client_msg) = serde_json::from_str::<ClientMessage>(&text) else {
            tracing::debug!("ignoring malformed WS message");
            continue;
        };

        match client_msg {
            ClientMessage::Cursor { x, y } => {
                let _ = inbound_state.tx.send(ServerMessage::Cursor {
                    user_id: inbound_user_id.clone(),
                    x,
                    y,
                });
            }
            ClientMessage::Focus { agent_id } => {
                let _ = inbound_state.tx.send(ServerMessage::Focus {
                    user_id: inbound_user_id.clone(),
                    agent_id,
                });
            }
            ClientMessage::Typing { agent_id } => {
                let _ = inbound_state.tx.send(ServerMessage::Typing {
                    user_id: inbound_user_id.clone(),
                    agent_id,
                });
            }
            ClientMessage::PositionUpdate {
                node_id,
                x,
                y,
                pinned,
            } => {
                // Persist to SQLite (position only; pinned is wire-only).
                let db = inbound_state.db.clone();
                let nid = node_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    db::set_position(&db, CANVAS_ID, &nid, x, y);
                })
                .await;

                // Broadcast to all (including sender — they need confirmation)
                let _ = inbound_state.tx.send(ServerMessage::PositionUpdate {
                    user_id: inbound_user_id.clone(),
                    node_id,
                    x,
                    y,
                    pinned,
                });
            }
        }
    }

    // Cleanup
    outbound.abort();
    {
        let mut sessions = state.sessions.lock();
        sessions.remove(&conn_id);
    }
    let _ = state.tx.send(ServerMessage::UserLeft {
        user_id: user_id.clone(),
    });
    tracing::info!(user_id = %user_id, "WS disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc;

    // An idle broadcast channel must still produce a Ping within one interval,
    // otherwise an upstream proxy culls the socket on its idle timeout.
    #[tokio::test]
    async fn outbound_emits_ping_when_idle() {
        // Keep `tx` alive for the test so the receiver never sees Closed.
        let (tx, _) = broadcast::channel::<ServerMessage>(16);
        let rx = tx.subscribe();
        let (sink, mut out) = mpsc::unbounded::<ws::Message>();
        let uid: Arc<str> = Arc::from("user-1");

        let handle = tokio::spawn(outbound_loop(sink, rx, uid, Duration::from_millis(20)));

        let msg = tokio::time::timeout(Duration::from_secs(1), out.next())
            .await
            .expect("a ping should arrive within the timeout")
            .expect("outbound channel should stay open");
        assert!(
            matches!(msg, ws::Message::Ping(_)),
            "idle socket should receive a keepalive Ping, got {msg:?}"
        );

        handle.abort();
        drop(tx);
    }

    // A real broadcast message still flows through (and pings don't clobber it).
    #[tokio::test]
    async fn outbound_forwards_broadcast_messages() {
        let (tx, _) = broadcast::channel::<ServerMessage>(16);
        let rx = tx.subscribe();
        let (sink, mut out) = mpsc::unbounded::<ws::Message>();
        let uid: Arc<str> = Arc::from("receiver");

        let handle = tokio::spawn(outbound_loop(
            sink,
            rx,
            uid,
            // Long interval so the test only observes the forwarded broadcast.
            Duration::from_secs(60),
        ));

        tx.send(ServerMessage::Cursor {
            user_id: Arc::from("other"),
            x: 1.0,
            y: 2.0,
        })
        .expect("broadcast send");

        let msg = tokio::time::timeout(Duration::from_secs(1), out.next())
            .await
            .expect("a message should arrive within the timeout")
            .expect("outbound channel should stay open");
        assert!(
            matches!(msg, ws::Message::Text(_)),
            "broadcast should be forwarded as Text, got {msg:?}"
        );

        handle.abort();
        drop(tx);
    }
}
