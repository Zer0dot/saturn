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
#[cfg(feature = "hosted")]
use saturn_app_auth::{extract_session_cookie, split_session_value, SessionSecret};

const CANVAS_ID: &str = "default";

/// Keepalive cadence, comfortably under proxy idle caps (~100-125s).
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);

/// Drains broadcasts to a client sink, pinging when idle; generic for tests.
async fn outbound_loop<S, E>(
    mut sink: S,
    mut rx: broadcast::Receiver<ServerMessage>,
    outbound_user_id: Arc<str>,
    ping_interval: Duration,
) where
    S: futures::Sink<ws::Message, Error = E> + Unpin,
{
    let mut ping = tokio::time::interval(ping_interval);
    // Consume the immediate first tick so the first ping waits a full interval.
    ping.tick().await;
    loop {
        tokio::select! {
            recv = rx.recv() => {
                let msg = match recv {
                    Ok(msg) => msg,
                    Err(broadcast::error::RecvError::Closed) => break,
                    // Lagged client skips ahead instead of disconnecting.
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
    #[cfg(feature = "hosted")]
    pub secret: SessionSecret,
    pub sessions: Mutex<HashMap<Uuid, Session>>,
    pub tx: broadcast::Sender<ServerMessage>,
}

pub struct Session {
    pub user_id: Arc<str>,
}

/// Presence identity from the upgrade request's signed session cookie.
/// Cookie value is `<identity>:<nonce>`; presence keys on identity only.
#[cfg(feature = "hosted")]
fn session_user_id(secret: &SessionSecret, headers: &HeaderMap) -> Result<String, &'static str> {
    let cookie_value = extract_session_cookie(headers).ok_or("no session cookie")?;
    let signed = secret
        .verify(&cookie_value)
        .ok_or("invalid cookie signature")?;
    Ok(split_session_value(&signed)
        .map_or(signed.as_str(), |(id, _)| id)
        .to_string())
}

/// Identity cookie name; MUST stay byte-identical to the runtime's
/// `api::auth::OPEN_COOKIE_NAME` (separate cargo root).
#[cfg(not(feature = "hosted"))]
pub const OPEN_COOKIE_NAME: &str = "saturn_user";
#[cfg(not(feature = "hosted"))]
const MAX_OPEN_ID_LEN: usize = 64;

/// Presence identity from the plain id cookie. Unverifiable here (no runtime
/// DB): open auth trusts the network, so presence is what the client claims.
#[cfg(not(feature = "hosted"))]
fn session_user_id(headers: &HeaderMap) -> Result<String, &'static str> {
    let header = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .ok_or("no cookie header")?;
    let value = header
        .split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(name, value)| *name == OPEN_COOKIE_NAME && !value.is_empty())
        .map(|(_, value)| value)
        .ok_or("no saturn_user cookie")?;
    // Ids are uuids; anything longer is a forged value, not an identity.
    if value.len() > MAX_OPEN_ID_LEN {
        return Err("saturn_user cookie too long");
    }
    // The runtime reserves this id; a forged presence must not wear it.
    if value.eq_ignore_ascii_case("system") {
        return Err("saturn_user names the reserved system id");
    }
    Ok(value.to_string())
}

/// Axum handler for `GET /ws`. Resolves the identity cookie then upgrades.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    #[cfg(feature = "hosted")]
    let resolved = session_user_id(&state.secret, &headers);
    #[cfg(not(feature = "hosted"))]
    let resolved = session_user_id(&headers);
    let user_id = match resolved {
        Ok(id) => id,
        Err(reason) => {
            tracing::warn!("WS upgrade rejected: {reason}");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };

    tracing::info!(user_id = %user_id, "WS upgrade accepted");
    // Arc<str> once: broadcasts clone a pointer, not a String (cursors ~30Hz×N).
    let user_id: Arc<str> = Arc::from(user_id);
    ws.on_upgrade(move |socket| handle_socket(socket, user_id, state))
        .into_response()
}

async fn handle_socket(socket: ws::WebSocket, user_id: Arc<str>, state: Arc<AppState>) {
    let conn_id = Uuid::new_v4();

    {
        let mut sessions = state.sessions.lock();
        sessions.insert(
            conn_id,
            Session {
                user_id: user_id.clone(),
            },
        );
    }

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

    let _ = state.tx.send(ServerMessage::UserJoined {
        user_id: user_id.clone(),
    });

    let (mut ws_tx, mut ws_rx) = socket.split();

    if let Ok(json) = serde_json::to_string(&welcome) {
        let _ = ws_tx.send(ws::Message::Text(json.into())).await;
    }

    let rx = state.tx.subscribe();
    let outbound_user_id = user_id.clone();

    let outbound = tokio::spawn(outbound_loop(ws_tx, rx, outbound_user_id, WS_PING_INTERVAL));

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
    use axum::http::header::COOKIE;
    use futures::channel::mpsc;

    fn cookie_headers(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, value.parse().unwrap());
        h
    }

    #[cfg(feature = "hosted")]
    #[test]
    fn hosted_upgrade_resolves_the_signed_identity_only() {
        use saturn_app_auth::COOKIE_NAME;
        let secret = SessionSecret::from_raw("test-secret-test-secret-test-secret-0000");
        let cookie = secret.mint(&saturn_app_auth::session_payload("google:123", "n0nce"));
        let ok = cookie_headers(&format!("{COOKIE_NAME}={cookie}"));
        assert_eq!(session_user_id(&secret, &ok).unwrap(), "google:123");
        assert!(
            session_user_id(&secret, &cookie_headers(&format!("{COOKIE_NAME}=garbage"))).is_err()
        );
        assert!(session_user_id(&secret, &HeaderMap::new()).is_err());
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn open_upgrade_reads_the_plain_id_cookie() {
        assert_eq!(OPEN_COOKIE_NAME, "saturn_user");
        let ok = cookie_headers("other=1; saturn_user=abc-123; x=y");
        assert_eq!(session_user_id(&ok).unwrap(), "abc-123");
        assert!(session_user_id(&HeaderMap::new()).is_err());
        assert!(session_user_id(&cookie_headers("saturn_user=")).is_err());
        let long = format!("saturn_user={}", "x".repeat(65));
        assert!(session_user_id(&cookie_headers(&long)).is_err());
        let max = format!("saturn_user={}", "x".repeat(64));
        assert_eq!(session_user_id(&cookie_headers(&max)).unwrap().len(), 64);
        assert!(session_user_id(&cookie_headers("saturn_user=System")).is_err());
        // An upgraded install's stale hosted cookie must not pass as an id.
        assert!(session_user_id(&cookie_headers("__Host-saturn_session=zzz")).is_err());
    }

    // Idle channel must Ping within one interval or proxies cull the socket.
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
