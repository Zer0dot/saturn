//! Readers of the event stream: [`SseClient`] over HTTP, [`Tap`] on the bus.

use super::{drain, get_req, Api, Reply};
use axum::body::BodyDataStream;
use axum::http::StatusCode;
use futures::{FutureExt, StreamExt};
use saturn::events::{Connection, EventBus, SystemEvent};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::broadcast;
use tower::ServiceExt;

/// `(event name, data)` of one whole frame; None for a keep-alive comment.
fn parse(frame: &[u8]) -> Option<(String, Value)> {
    let text = std::str::from_utf8(frame).unwrap();
    if text.starts_with(':') {
        return None;
    }
    let (name, data) = text
        .strip_prefix("event: ")
        .and_then(|text| text.strip_suffix("\n\n"))
        .and_then(|text| text.split_once("\ndata: "))
        .unwrap_or_else(|| panic!("malformed frame: {text:?}"));
    let data = serde_json::from_str(data).unwrap_or_else(|e| panic!("{name}: {e}: {data}"));
    Some((name.to_string(), data))
}

/// One `GET /events` stream, past its first `stream.reset`.
pub struct SseClient {
    api: Api,
    body: BodyDataStream,
    pub connection_id: String,
    revision: u64,
}

impl SseClient {
    pub async fn open(api: &Api) -> Self {
        let request = get_req("/api/v1/events", &api.cookie);
        let response = api.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let mut client = Self {
            api: api.clone(),
            body: response.into_body().into_data_stream(),
            connection_id: String::new(),
            revision: 0,
        };
        let (name, reset) = client.next_frame().await;
        assert_eq!(
            (name.as_str(), &reset["reason"]),
            ("stream.reset", &json!("connected"))
        );
        client.connection_id = reset["connection_id"].as_str().unwrap().to_string();
        client
    }

    /// Replaces the agent set under the next revision.
    pub async fn subscribe(&mut self, agent_ids: &[&str]) -> Reply {
        self.revision += 1;
        put_subscriptions(&self.api, &self.connection_id, self.revision, agent_ids).await
    }

    pub async fn next_frame(&mut self) -> (String, Value) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let bytes = self.body.next().await.expect("stream ended").unwrap();
                if let Some(frame) = parse(&bytes) {
                    return frame;
                }
            }
        })
        .await
        .expect("an SSE event within the deadline")
    }

    pub async fn next(&mut self) -> Value {
        self.next_frame().await.1
    }

    /// The next event called `name`, skipping others.
    pub async fn next_named(&mut self, name: &str) -> Value {
        loop {
            let (got, data) = self.next_frame().await;
            if got == name {
                return data;
            }
        }
    }

    /// The public events already queued, without waiting.
    pub fn drain(&mut self) -> Vec<Value> {
        let queued = std::iter::from_fn(|| self.body.next().now_or_never().flatten());
        queued
            .filter_map(|bytes| parse(&bytes.unwrap()))
            .map(|(_, data)| data)
            .collect()
    }
}

pub async fn put_subscriptions(
    api: &Api,
    connection_id: &str,
    revision: u64,
    agent_ids: &[&str],
) -> Reply {
    let body =
        json!({"connection_id": connection_id, "revision": revision, "agent_ids": agent_ids});
    api.put("/api/v1/events/subscriptions", body).await
}

/// A bus connection subscribed to `agents`, yielding global and detail events
/// in emission order.
pub struct Tap {
    connection: Connection,
    global: broadcast::Receiver<SystemEvent>,
}

impl Tap {
    pub fn new(bus: &EventBus, agents: &[&str]) -> Self {
        let connection = bus.connect("tap");
        let set = agents.iter().map(|id| id.to_string()).collect();
        bus.set_agents(connection.id(), "tap", 1, set).unwrap();
        let global = bus.subscribe();
        let mut tap = Self { connection, global };
        assert_eq!(tap.drain().len(), 1 + agents.len(), "reset and snapshots");
        tap
    }

    pub async fn next(&mut self) -> Value {
        parse(&self.connection.next().await.bytes).unwrap().1
    }

    /// The events already queued, without waiting; panics on a private one,
    /// which would reach its viewer's connections alone.
    pub fn drain(&mut self) -> Vec<Value> {
        for event in drain(&mut self.global) {
            let private = matches!(event, SystemEvent::ForViewer { .. });
            assert!(!private, "private event: {event:?}");
        }
        std::iter::from_fn(|| self.connection.next().now_or_never())
            .map(|frame| parse(&frame.bytes).unwrap().1)
            .collect()
    }

    /// The entries of the queued `agent.history_updated` events.
    pub fn drain_history(&mut self) -> Vec<Value> {
        self.drain()
            .into_iter()
            .filter(|event| event["type"] == "agent_history_updated")
            .map(|mut event| event["entry"].take())
            .collect()
    }
}
