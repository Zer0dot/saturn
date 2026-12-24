//! Turns that all start at once, each over a long history.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use genai::chat::ChatMessage;
use saturn::api::AppState;
use saturn::db::{self, Agent};
use sqlx::SqlitePool;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::common::{
    create_test_agent, create_test_message, exec, openai_chat_sse, scalar,
    test_app_with_config_and_state, test_config, test_executor, wait_until,
};
use crate::support::dispatcher_deps;

const MODEL: &str = "openai::gpt-4o";
const DEADLINE: Duration = Duration::from_secs(120);

/// A real disk directory: `/tmp` is often memory-backed.
pub fn disk_dir() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

pub async fn file_pool(dir: &Path) -> SqlitePool {
    let config = saturn::config::DatabaseConfig {
        path: dir.join("canvas.db").display().to_string(),
        max_connections: 10,
        ..Default::default()
    };
    let pool = db::create_pool(&config).await.unwrap();
    db::run_migrations(&pool).await.unwrap();
    pool
}

/// One provider for every turn. It notes when each request had fully arrived
/// and holds the reply until released, so no turn ends before all have started.
#[derive(Clone)]
struct Provider {
    arrivals: mpsc::UnboundedSender<(Instant, Bytes)>,
    released: watch::Receiver<bool>,
}

async fn reply(State(mut provider): State<Provider>, body: Bytes) -> impl IntoResponse {
    provider.arrivals.send((Instant::now(), body)).unwrap();
    provider.released.wait_for(|released| *released).await.ok();
    let body = openai_chat_sse("done", &[]);
    ([(CONTENT_TYPE, "text/event-stream")], body)
}

/// Idle agents with a history each, on a file database, and the API over them.
pub struct Crowd {
    pub state: AppState,
    agents: Vec<Agent>,
    rows: usize,
    text: String,
    api: SocketAddr,
    _dir: tempfile::TempDir,
}

/// Every agent starting a turn at once, until the last one asked its provider.
/// Probes fall due at a fixed rate throughout and are timed from when they were
/// due, so a stall weighs by its length.
pub struct Burst {
    pub started: Instant,
    /// From the start to each turn's first provider request, in order.
    pub requests: Vec<Duration>,
    /// Until a 1 ms timer had woken its task.
    pub timers: Vec<Duration>,
    /// Until `/health` had answered over a new connection.
    pub health: Vec<Duration>,
}

impl Crowd {
    /// `agents` agents with `rows` history rows of `text`, no two rows alike.
    pub async fn new(agents: usize, rows: usize, text: &str) -> Self {
        let mut config = test_config();
        config.skills.enabled = false;
        config.skills.scout.enabled = false;
        config.tools.scout_interval_turns = 0;
        let (_app, mut state) = test_app_with_config_and_state(config).await;
        let dir = disk_dir();
        state.pool = file_pool(dir.path()).await;
        state.dispatcher_cap.store(agents, Ordering::Relaxed);
        let pool = &state.pool;
        let mut crowd = Vec::new();
        for n in 0..agents {
            crowd.push(create_test_agent(pool, &format!("agent {n}"), None).await);
        }
        exec(pool, "UPDATE agents SET model = ?", &[MODEL]).await;
        let row = format!("@ {text}");
        let [user, assistant] = [ChatMessage::user(row.as_str()), ChatMessage::assistant(row)]
            .map(|message| serde_json::to_string(&message).unwrap());
        let sql = format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows}) \
             INSERT INTO agent_history (id, agent_id, message_json, from_label, created_at) \
             SELECT id || i, id, \
             replace(CASE i % 2 WHEN 1 THEN ? ELSE ? END, '@', title || ' row ' || i), \
             CASE i % 2 WHEN 1 THEN 'user' ELSE 'self' END, 0 FROM agents, n ORDER BY agents.id, i"
        );
        exec(pool, &sql, &[&user, &assistant]).await;
        // From here on, or a pass could leave the seed's checkpoint to a turn.
        tokio::spawn(db::run_checkpointer(pool.clone()));
        Self {
            api: served(state.clone()).await,
            state,
            agents: crowd,
            rows,
            text: text.to_owned(),
            _dir: dir,
        }
    }

    /// One turn of every agent. All messages wait when the dispatcher starts.
    pub async fn burst(&self) -> Burst {
        let state = &self.state;
        for agent in &self.agents {
            create_test_message(&state.pool, &agent.id, "go").await;
        }
        let (arrivals, mut arrived) = mpsc::unbounded_channel();
        let (release, released) = watch::channel(false);
        let provider = post(reply).with_state(Provider { arrivals, released });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let provider = tokio::spawn(async move { axum::serve(listener, provider).await });
        let ctx = test_executor(state, MODEL, &endpoint);
        let deps = dispatcher_deps(state, &ctx, (*state.config).clone());

        let (stop, stopped) = watch::channel(());
        let started = Instant::now();
        let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
        let timers = probes(1, &stopped, || std::future::ready(()));
        let api = self.api;
        let health = probes(2, &stopped, move || health_check(api));
        let (mut requests, mut bodies) = (Vec::new(), Vec::new());
        while requests.len() < self.agents.len() {
            let next = tokio::time::timeout(DEADLINE, arrived.recv()).await;
            let (at, body) = next.expect("a turn never asked its provider").unwrap();
            requests.push(at - started);
            bodies.push(body);
        }
        stop.send(()).unwrap();
        for body in bodies {
            let body = std::str::from_utf8(&body).unwrap();
            assert_eq!(body.matches(&self.text).count(), self.rows);
        }

        release.send(true).unwrap();
        wait_until("every turn ends", DEADLINE, || async {
            let sql = "SELECT (SELECT COUNT(*) FROM agents WHERE status != 'idle') \
                       + (SELECT COUNT(*) FROM messages WHERE NOT processed)";
            scalar::<i64>(&state.pool, sql, &[]).await == 0
        })
        .await;
        dispatcher.abort();
        provider.abort();
        Burst {
            started,
            requests,
            timers: timers.await.unwrap(),
            health: health.await.unwrap(),
        }
    }
}

/// Runs `probe` every `period` ms until stopped; how long after its due time
/// each one finished.
fn probes<F>(
    period: u64,
    stopped: &watch::Receiver<()>,
    probe: impl Fn() -> F + Send + 'static,
) -> JoinHandle<Vec<Duration>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let stopped = stopped.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(period));
        let mut running = JoinSet::new();
        while !stopped.has_changed().unwrap() {
            let due = timer.tick().await;
            let probe = probe();
            running.spawn(async move {
                probe.await;
                due.elapsed()
            });
        }
        running.join_all().await
    })
}

/// The runtime's API over `state`, once it answers.
async fn served(state: AppState) -> SocketAddr {
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    tokio::spawn(async move { saturn::api::serve(state, "127.0.0.1", address.port()).await });
    wait_until("the API listens", DEADLINE, || async {
        TcpStream::connect(address).await.is_ok()
    })
    .await;
    address
}

/// `/health` over a new connection.
async fn health_check(api: SocketAddr) {
    let mut stream = TcpStream::connect(api).await.unwrap();
    let request = b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream.write_all(request).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
}

/// On few cores, turns that take all of them stall every other task; on any
/// number, work done per accepted connection stalls the ones behind it. Either
/// fills most of the burst, unlike the hiccups of a busy test host.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_turns_delays_neither_timers_nor_health_checks() {
    let crowd = Crowd::new(60, 10, &"one two three four ".repeat(125)).await;
    let burst = crowd.burst().await;
    for (what, mut delays) in [("timers", burst.timers), ("health", burst.health)] {
        delays.sort_unstable();
        let p75 = delays[delays.len() * 3 / 4];
        assert!(p75 < Duration::from_millis(50), "{what}: {p75:?}");
    }
}
