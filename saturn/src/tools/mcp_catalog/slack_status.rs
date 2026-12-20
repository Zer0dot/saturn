//! Slack's loading indicator belongs to a thread, not a message. One writer
//! serializes transitions even across Socket Mode reconnects and fast replies.
use super::Chat;
use crate::tools::http_integration::chat_request;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{sleep_until, Instant},
};

#[derive(Clone, Hash, PartialEq, Eq)]
struct Thread {
    watcher: String,
    channel: String,
    root: String,
}
#[derive(Default)]
struct State {
    pending: HashMap<String, Instant>,
    changed: Arc<Notify>,
}
#[derive(Default)]
struct Registry {
    committing: HashSet<String>,
    threads: HashMap<Thread, State>,
}
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

// Register before committing the inbox row: another task can consume the
// reply before the SQLite commit future wakes up. Rollback never signals Slack.
pub(crate) struct Reservation(String);
impl Reservation {
    pub(crate) fn new(reply: String) -> Self {
        REGISTRY.lock().unwrap().committing.insert(reply.clone());
        Self(reply)
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        REGISTRY.lock().unwrap().committing.remove(&self.0);
    }
}

const TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Finish(String);
impl Finish {
    pub(crate) fn new(reply: &str) -> Self {
        Self(reply.into())
    }
}
impl Drop for Finish {
    fn drop(&mut self) {
        let mut registry = REGISTRY.lock().unwrap();
        if registry.committing.remove(&self.0) {
            return;
        }
        for state in registry.threads.values_mut() {
            if state.pending.remove(&self.0).is_some() {
                state.changed.notify_one();
                break;
            }
        }
    }
}

pub(crate) fn start(
    watcher: &str,
    channel: &str,
    root: &str,
    reply: Reservation,
    bot: &str,
    #[cfg(test)] fixture: Option<&str>,
) {
    let key = Thread {
        watcher: watcher.into(),
        channel: channel.into(),
        root: root.into(),
    };
    let mut registry = REGISTRY.lock().unwrap();
    if !registry.committing.remove(&reply.0) {
        return;
    }
    let threads = &mut registry.threads;
    if threads.len() >= 128 && !threads.contains_key(&key) {
        tracing::warn!("Slack status capacity reached");
        return;
    }
    let fresh = !threads.contains_key(&key);
    let state = threads.entry(key.clone()).or_default();
    if state.pending.len() >= 128 {
        return;
    }
    state
        .pending
        .insert(reply.0.clone(), Instant::now() + TIMEOUT);
    if fresh {
        let endpoint = "https://slack.com/api/agents.sessions.setStatus".to_owned();
        #[cfg(test)]
        let endpoint = fixture.map_or(endpoint, |base| format!("{base}/agents.sessions.setStatus"));
        tokio::spawn(key.run(bot.to_owned(), endpoint));
    } else {
        state.changed.notify_one();
    }
}
impl Thread {
    async fn run(self, bot: String, endpoint: String) {
        let mut processing = false;
        loop {
            let wait = {
                let mut registry = REGISTRY.lock().unwrap();
                let threads = &mut registry.threads;
                let state = threads.get_mut(&self).unwrap();
                state.pending.retain(|_, until| *until > Instant::now());
                match (processing, state.pending.values().min()) {
                    (false, None) => {
                        threads.remove(&self);
                        return;
                    }
                    (true, Some(until)) => Some((state.changed.clone(), *until)),
                    _ => None,
                }
            };
            if let Some((changed, until)) = wait {
                tokio::select! { _=changed.notified()=>(), _=sleep_until(until)=>() }
                continue;
            }
            processing = !processing;
            let status = if processing { "processing" } else { "active" };
            // A timeout can also mean the write succeeded. Always attempt
            // the matching clear; retry that idempotent write once.
            for _ in 0..if processing { 1 } else { 2 } {
                let body = json!({"channel_id":self.channel,"thread_ts":self.root,"status":status});
                let result = chat_request(
                    Chat::Slack,
                    &endpoint,
                    Some(&bot),
                    &Default::default(),
                    Some(body),
                    Duration::from_secs(3),
                )
                .await;
                if result
                    .is_ok_and(|s| serde_json::from_str::<Value>(&s).is_ok_and(|v| v["ok"] == true))
                {
                    break;
                }
                tracing::warn!(integration_id=%self.watcher,"Slack status update failed");
            }
        }
    }
}

#[test]
fn slack_clears_after_last_pending_turn_times_out_and_retries_failed_clear() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    super::with_local_http(async {
        let server = MockServer::start().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |request: &wiremock::Request| {
                let status = request.body_json::<Value>().unwrap()["status"].clone();
                tx.send(status).unwrap();
                let ok = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != 1;
                ResponseTemplate::new(200).set_body_json(json!({"ok":ok}))
            })
            .expect(3)
            .mount(&server)
            .await;
        let begin = |reply| {
            start(
                "w",
                "D0123456789",
                "1800000000.000000",
                reply,
                "xoxb-test",
                Some(&server.uri()),
            )
        };
        let fast = Reservation::new("fast".into());
        drop(Finish::new("fast"));
        begin(fast);
        begin(Reservation::new("first".into()));
        begin(Reservation::new("second".into()));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .unwrap()
                .unwrap(),
            "processing"
        );
        drop(Finish::new("first"));
        tokio::time::pause();
        tokio::time::advance(TIMEOUT + Duration::from_secs(1)).await;
        tokio::time::resume();
        for _ in 0..2 {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                "active"
            );
        }
        server.verify().await;
    });
}
