//! Delivery of [`SystemEvent`]s: a broadcast of global events for in-process
//! consumers and one bounded FIFO queue per SSE connection. Detail events
//! reach only the connections subscribed to their agent.

use super::{history_entry_json, SystemEvent};
use bytes::Bytes;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{broadcast, Notify};

/// Mirrored by the client as `SUBSCRIPTION_CAP`.
pub const MAX_SUBSCRIBED_AGENTS: usize = 16;
const MAX_QUEUED_FRAMES: usize = 4096;
const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct EventBus(Arc<Inner>);

struct Inner {
    global: broadcast::Sender<SystemEvent>,
    hub: Mutex<Hub>,
}

#[derive(Default)]
struct Hub {
    peers: HashMap<String, Peer>,
    /// Text of each agent's current provider attempt.
    live: HashMap<String, LiveText>,
}

#[derive(Default)]
struct Peer {
    viewer: String,
    revision: u64,
    agents: BTreeSet<String>,
    queue: VecDeque<Frame>,
    bytes: usize,
    wake: Arc<Notify>,
}

#[derive(Clone, Default)]
struct LiveText {
    content: String,
    reasoning: String,
}

/// One encoded SSE frame; `bytes` is shared by every receiver.
#[derive(Clone)]
pub struct Frame {
    pub bytes: Bytes,
    /// Addressed to this connection's viewer alone.
    pub private: bool,
}

/// Dropping it removes the connection and its subscriptions.
pub struct Connection {
    id: String,
    wake: Arc<Notify>,
    bus: EventBus,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SubscribeError {
    /// Also returned for another viewer's connection.
    UnknownConnection,
    StaleRevision,
}

fn encode(event: &SystemEvent) -> Option<Bytes> {
    let mut frame = format!("event: {}\ndata: ", event.event_name()).into_bytes();
    if let Err(error) = serde_json::to_writer(&mut frame, event) {
        tracing::error!(event = event.event_name(), %error, "SSE event dropped (not serializable)");
        return None;
    }
    frame.extend_from_slice(b"\n\n");
    Some(frame.into())
}

fn reset(connection_id: &str, reason: &str) -> Bytes {
    encode(&SystemEvent::StreamReset {
        connection_id: connection_id.to_string(),
        reason: reason.to_string(),
    })
    .expect("a reset holds only strings")
}

impl Peer {
    /// False when the queue was full: a reset replaced it, dropping `bytes`
    /// and every subscription.
    fn push(&mut self, id: &str, bytes: Bytes, private: bool) -> bool {
        let lagged = !self.queue.is_empty()
            && (self.queue.len() >= MAX_QUEUED_FRAMES
                || self.bytes + bytes.len() > MAX_QUEUED_BYTES);
        let frame = if lagged {
            tracing::warn!(connection_id = id, "SSE connection lagged, resetting it");
            self.queue.clear();
            self.bytes = 0;
            self.agents.clear();
            Frame {
                bytes: reset(id, "lagged"),
                private: false,
            }
        } else {
            Frame { bytes, private }
        };
        self.bytes += frame.bytes.len();
        self.queue.push_back(frame);
        self.wake.notify_one();
        !lagged
    }
}

impl Hub {
    fn track(&mut self, event: &SystemEvent) {
        match event {
            SystemEvent::AgentStreamChunk { agent_id, content } => {
                let live = self.live.entry(agent_id.clone()).or_default();
                live.content.push_str(content);
            }
            SystemEvent::AgentReasoningChunk { agent_id, content } => {
                let live = self.live.entry(agent_id.clone()).or_default();
                live.reasoning.push_str(content);
            }
            SystemEvent::AgentStreamEnd { agent_id: id }
            | SystemEvent::AgentTerminated { id, .. } => {
                self.live.remove(id);
            }
            SystemEvent::AgentStatusChanged { id, status } if status != "executing" => {
                self.live.remove(id);
            }
            _ => {}
        }
    }

    fn is_watched(&self, agent_id: &str) -> bool {
        self.peers
            .values()
            .any(|peer| peer.agents.contains(agent_id))
    }

    fn deliver(&mut self, bytes: &Bytes, private: bool, wanted: impl Fn(&Peer) -> bool) {
        for (id, peer) in self.peers.iter_mut().filter(|(_, peer)| wanted(peer)) {
            peer.push(id, bytes.clone(), private);
        }
    }

    fn deliver_detail(&mut self, agent_id: &str, bytes: &Bytes) {
        self.deliver(bytes, false, |peer| peer.agents.contains(agent_id));
    }

    fn pop(&mut self, id: &str) -> Option<Frame> {
        let peer = self.peers.get_mut(id)?;
        let frame = peer.queue.pop_front()?;
        peer.bytes -= frame.bytes.len();
        Some(frame)
    }
}

impl EventBus {
    /// `capacity` bounds the in-process broadcast of global events.
    pub fn channel(capacity: usize) -> (Self, broadcast::Receiver<SystemEvent>) {
        let (global, receiver) = broadcast::channel(capacity);
        let hub = Mutex::default();
        (Self(Arc::new(Inner { global, hub })), receiver)
    }

    /// Global events only; detail events reach [`Connection`]s alone.
    pub fn subscribe(&self) -> broadcast::Receiver<SystemEvent> {
        self.0.global.subscribe()
    }

    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Never held across an `.await`.
    fn hub(&self) -> MutexGuard<'_, Hub> {
        self.0.hub.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn emit(&self, event: SystemEvent) {
        tracing::debug!(event = event.event_name(), "emit");
        if let Some(agent_id) = event.detail_agent() {
            // One critical section: a snapshot holds a chunk or precedes it.
            let mut hub = self.hub();
            hub.track(&event);
            if hub.is_watched(agent_id) {
                if let Some(bytes) = encode(&event) {
                    hub.deliver_detail(agent_id, &bytes);
                }
            }
            return;
        }
        let (viewer, wire) = match &event {
            SystemEvent::ForViewer { viewer_id, event } => (Some(viewer_id), event.as_ref()),
            event => (None, event),
        };
        let connected = !self.hub().peers.is_empty();
        let bytes = connected.then(|| encode(wire)).flatten();
        let mut hub = self.hub();
        hub.track(&event);
        if let Some(bytes) = bytes {
            hub.deliver(&bytes, viewer.is_some(), |peer| {
                viewer.is_none_or(|viewer| *viewer == peer.viewer)
            });
        }
        drop(hub);
        // Fails only without in-process receivers.
        let _ = self.0.global.send(event);
    }

    /// Emits `agent.history_updated` for a persisted row; an unwatched row is
    /// never serialized.
    pub fn emit_history(
        &self,
        agent_id: &str,
        message: &genai::chat::ChatMessage,
        from_label: &str,
        row: &crate::db::AppendedHistoryRow,
    ) {
        if !self.hub().is_watched(agent_id) {
            return;
        }
        let event = history_entry_json(message, from_label, row).map(|entry| {
            SystemEvent::AgentHistoryUpdated {
                agent_id: agent_id.to_string(),
                entry,
            }
        });
        if let Some(bytes) = event.as_ref().and_then(encode) {
            self.hub().deliver_detail(agent_id, &bytes);
        }
    }

    pub fn connect(&self, viewer_id: &str) -> Connection {
        let id = uuid::Uuid::new_v4().to_string();
        let mut peer = Peer {
            viewer: viewer_id.to_string(),
            ..Default::default()
        };
        peer.push(&id, reset(&id, "connected"), false);
        let wake = peer.wake.clone();
        self.hub().peers.insert(id.clone(), peer);
        Connection {
            id,
            wake,
            bus: self.clone(),
        }
    }

    /// Replaces the connection's agent set, queueing a snapshot of the live
    /// text of each added agent.
    pub fn set_agents(
        &self,
        connection_id: &str,
        viewer_id: &str,
        revision: u64,
        agents: BTreeSet<String>,
    ) -> Result<(), SubscribeError> {
        let mut hub = self.hub();
        let Hub { peers, live } = &mut *hub;
        let peer = peers
            .get_mut(connection_id)
            .filter(|peer| peer.viewer == viewer_id)
            .ok_or(SubscribeError::UnknownConnection)?;
        if revision <= peer.revision {
            return Err(SubscribeError::StaleRevision);
        }
        peer.revision = revision;
        let added: Vec<_> = agents.difference(&peer.agents).cloned().collect();
        peer.agents = agents;
        for agent_id in added {
            let LiveText { content, reasoning } = live.get(&agent_id).cloned().unwrap_or_default();
            let snapshot = encode(&SystemEvent::AgentStreamSnapshot {
                agent_id,
                content,
                reasoning,
            });
            if snapshot.is_some_and(|bytes| !peer.push(connection_id, bytes, false)) {
                break;
            }
        }
        Ok(())
    }
}

impl Connection {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The next queued frame; cancelling the wait loses none.
    pub async fn next(&self) -> Frame {
        loop {
            if let Some(frame) = self.bus.hub().pop(&self.id) {
                return frame;
            }
            self.wake.notified().await;
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.bus.hub().peers.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{AppendedHistoryRow, MessageSender};
    use crate::test_support::{payload, queued, tap};
    use genai::chat::ChatMessage;
    use serde_json::{json, Value};

    fn chunk(content: &str) -> SystemEvent {
        SystemEvent::AgentStreamChunk {
            agent_id: "a".into(),
            content: content.into(),
        }
    }

    fn reasoning(content: &str) -> SystemEvent {
        SystemEvent::AgentReasoningChunk {
            agent_id: "a".into(),
            content: content.into(),
        }
    }

    fn stream_end() -> SystemEvent {
        SystemEvent::AgentStreamEnd {
            agent_id: "a".into(),
        }
    }

    fn status(status: &str) -> SystemEvent {
        SystemEvent::AgentStatusChanged {
            id: "a".into(),
            status: status.into(),
        }
    }

    fn terminated() -> SystemEvent {
        SystemEvent::AgentTerminated {
            id: "a".into(),
            reason: "test".into(),
        }
    }

    fn watch(bus: &EventBus, connection: &Connection, revision: u64, agents: &[&str]) {
        let set = agents.iter().map(|id| id.to_string()).collect();
        bus.set_agents(connection.id(), "v", revision, set).unwrap();
    }

    fn snapshot(content: &str, reasoning: &str) -> Value {
        json!({"type": "agent_stream_snapshot", "agent_id": "a", "content": content,
            "reasoning": reasoning})
    }

    fn chunk_json(content: &str) -> Value {
        json!({"type": "agent_stream_chunk", "agent_id": "a", "content": content})
    }

    fn lagged(connection: &Connection) -> Value {
        json!({"type": "stream_reset", "connection_id": connection.id(), "reason": "lagged"})
    }

    #[tokio::test]
    async fn a_mid_stream_subscriber_continues_exactly_where_the_snapshot_ends() {
        let bus = EventBus::channel(8).0;
        let connection = bus.connect("v");
        let reset = connection.next().await;
        assert_eq!(
            String::from_utf8(reset.bytes.to_vec()).unwrap(),
            format!(
                "event: stream.reset\ndata: {{\"type\":\"stream_reset\",\"connection_id\":\"{}\",\
                 \"reason\":\"connected\"}}\n\n",
                connection.id()
            )
        );
        for event in [reasoning("why"), chunk("one\n"), chunk("two")] {
            bus.emit(event);
        }
        assert!(queued(&connection).is_empty(), "not subscribed yet");
        watch(&bus, &connection, 1, &["a"]);
        bus.emit(chunk(" three"));
        // Already subscribed: no second snapshot for `a`, an empty one for `b`.
        watch(&bus, &connection, 2, &["a", "b"]);
        let empty = json!({"type": "agent_stream_snapshot", "agent_id": "b", "content": "",
            "reasoning": ""});
        assert_eq!(
            queued(&connection),
            [snapshot("one\ntwo", "why"), chunk_json(" three"), empty]
        );
        watch(&bus, &connection, 3, &["b"]);
        bus.emit(chunk(" four"));
        assert!(queued(&connection).is_empty(), "unsubscribed");
        watch(&bus, &connection, 4, &["a"]);
        assert_eq!(
            queued(&connection),
            [snapshot("one\ntwo three four", "why")]
        );
    }

    #[tokio::test]
    async fn live_text_ends_with_the_attempt_and_never_repeats_the_final_row() {
        for end in [stream_end(), status("reconnecting"), terminated()] {
            let bus = EventBus::channel(8).0;
            bus.emit(chunk("draft"));
            bus.emit(status("executing"));
            let connection = bus.connect("v");
            watch(&bus, &connection, 1, &["a"]);
            assert_eq!(queued(&connection)[1], snapshot("draft", ""));
            bus.emit(end);
            let late = bus.connect("v");
            watch(&bus, &late, 1, &["a"]);
            assert_eq!(queued(&late)[1], snapshot("", ""));
            let row = AppendedHistoryRow {
                seq: 7,
                created_at: 1,
                message_id: None,
                msg_type: None,
                origin: crate::history_projection::HistoryOrigin::Agent,
                task_labels: Default::default(),
                integration_ids: Vec::new(),
            };
            bus.emit_history("a", &ChatMessage::assistant("draft"), "self", &row);
            let rows = queued(&late);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["type"], "agent_history_updated");
            assert_eq!(rows[0]["entry"]["seq"], 7);
            queued(&connection);
            bus.emit(chunk("restored"));
            assert_eq!(queued(&connection), [chunk_json("restored")]);
        }
    }

    #[tokio::test]
    async fn a_full_queue_becomes_one_reset_without_subscriptions() {
        let bus = EventBus::channel(8).0;
        let connection = bus.connect("v");
        connection.next().await;
        watch(&bus, &connection, 1, &["a"]);
        connection.next().await;
        for _ in 0..MAX_QUEUED_FRAMES {
            bus.emit(status("executing"));
        }
        assert_eq!(queued(&connection).len(), MAX_QUEUED_FRAMES);
        for _ in 0..=MAX_QUEUED_FRAMES {
            bus.emit(status("executing"));
        }
        bus.emit(chunk("unwatched"));
        bus.emit(status("executing"));
        let frames = queued(&connection);
        assert_eq!(frames.len(), 2, "the reset, then later global events");
        assert_eq!(frames[0], lagged(&connection));
        assert_eq!(
            bus.set_agents(connection.id(), "v", 1, ["a".to_string()].into()),
            Err(SubscribeError::StaleRevision),
            "a reset keeps the last applied revision"
        );
        watch(&bus, &connection, 2, &["a"]);
        bus.emit(chunk(" live"));
        assert_eq!(
            queued(&connection),
            [snapshot("unwatched", ""), chunk_json(" live")]
        );
    }

    #[tokio::test]
    async fn queued_bytes_are_bounded_but_one_oversized_frame_passes() {
        let bus = EventBus::channel(8).0;
        let connection = bus.connect("v");
        connection.next().await;
        let half = "x".repeat(MAX_QUEUED_BYTES / 2);
        // Fails if bytes that left the queue still count.
        let two_frames_fit = || {
            for _ in 0..2 {
                bus.emit(status("executing"));
            }
            let frame = json!({"type": "agent_status_changed", "id": "a", "status": "executing"});
            assert_eq!(queued(&connection), [frame.clone(), frame]);
        };
        bus.emit(chunk(&half));
        bus.emit(chunk(&half));
        // `c` follows the snapshot that overflows and gets none.
        watch(&bus, &connection, 1, &["a", "b", "c"]);
        assert_eq!(queued(&connection), [lagged(&connection)]);
        two_frames_fit();
        bus.emit(stream_end());
        watch(&bus, &connection, 2, &["a"]);
        assert_eq!(queued(&connection), [snapshot("", "")]);
        bus.emit(chunk(&format!("{half}{half}")));
        assert_eq!(queued(&connection).len(), 1);
        two_frames_fit();
    }

    #[tokio::test]
    async fn a_token_flood_never_lags_an_in_process_receiver() {
        let (bus, mut rx) = EventBus::channel(64);
        let connection = tap(&bus, "a").await;
        for _ in 0..10_000 {
            bus.emit(chunk("token"));
        }
        let sent = SystemEvent::MessageSent {
            id: "m".into(),
            sender: MessageSender::User("u".into()),
            to: "a".into(),
            msg_type: "standard".into(),
            urgency: "normal".into(),
            payload: "go".into(),
            created_at: 0,
            workstream: None,
            attachments: Vec::new(),
        };
        bus.emit(sent);
        let first = rx.try_recv().expect("no lag and no detail event");
        assert!(matches!(first, SystemEvent::MessageSent { .. }));
        assert_eq!(queued(&connection)[0], lagged(&connection));
    }

    #[tokio::test]
    async fn subscribers_share_one_encoding_and_leave_an_empty_hub() {
        let bus = EventBus::channel(8).0;
        let (first, second) = (tap(&bus, "a").await, tap(&bus, "a").await);
        for event in [status("executing"), chunk("shared")] {
            bus.emit(event);
            let (one, two) = (first.next().await, second.next().await);
            assert_eq!(one.bytes.as_ptr(), two.bytes.as_ptr());
        }
        bus.emit(SystemEvent::ForViewer {
            viewer_id: "tap".into(),
            event: Box::new(status("idle")),
        });
        let private = first.next().await;
        assert!(private.private);
        assert_eq!(payload(&private)["type"], "agent_status_changed");
        drop((first, second));
        assert!(bus.hub().peers.is_empty());
        assert_eq!(bus.hub().live.len(), 1);
        bus.emit(terminated());
        assert!(bus.hub().live.is_empty());
    }
}
