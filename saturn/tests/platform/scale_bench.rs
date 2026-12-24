//! Scaling micro-benchmarks. Each opted-in test prints one JSON line; run them
//! alone, from `saturn/`:
//! `SATURN_SCALE_BENCH=1 cargo test --release --test platform scale_bench -- --nocapture --test-threads 1`
//! Timings compare only within one host and build profile.

use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use genai::chat::{ChatMessage, ChatRole};
use saturn::db::{self, MessageSender};
use saturn::events::{EventBus, SystemEvent};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{
    ask_callback, create_test_agent, create_test_message, empty_interrupt_map, exec,
    openai_chat_sse, openai_tool_call, say, test_app_with_config_and_state, test_config,
    test_credential_key, test_executor, InOrder,
};
use crate::turn_burst::{disk_dir, file_pool, Crowd};

/// Tokens per preloaded history row.
const ROW_TOKENS: usize = 500;

fn report(bench: &str, runs: Vec<Value>) {
    let debug = cfg!(debug_assertions);
    println!(
        "{}",
        json!({ "bench": bench, "debug_build": debug, "runs": runs })
    );
}

/// `n` common words, one cl100k token each.
fn words(n: usize) -> String {
    let words = [
        "one", "two", "three", "four", "five", "six", "seven", "eight",
    ];
    let text: Vec<_> = words.into_iter().cycle().take(n).collect();
    text.join(" ")
}

fn ms(elapsed: Duration) -> f64 {
    elapsed.as_micros() as f64 / 1000.0
}

/// Nearest-rank percentiles, in milliseconds.
fn summary(mut samples: Vec<Duration>) -> Value {
    samples.sort_unstable();
    let at = |q: f64| {
        let rank = (samples.len() as f64 * q).ceil() as usize;
        samples.get(rank.max(1) - 1).copied().map(ms)
    };
    json!({ "n": samples.len(), "p50": at(0.5), "p99": at(0.99), "max": at(1.0) })
}

/// `rounds` sequential timings of `work`.
async fn timed<T, E, F>(rounds: usize, work: impl Fn() -> F) -> Vec<Duration>
where
    E: std::fmt::Debug,
    F: Future<Output = Result<T, E>>,
{
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = Instant::now();
        work().await.unwrap();
        samples.push(started.elapsed());
    }
    samples
}

/// Scripted provider that notes when each request had fully arrived, and what
/// the first one said.
struct Clocked {
    replies: InOrder,
    arrivals: Arc<Mutex<Vec<Instant>>>,
    first: Arc<OnceLock<String>>,
}

impl Respond for Clocked {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.arrivals.lock().unwrap().push(Instant::now());
        let body = || String::from_utf8(request.body.clone()).unwrap();
        self.first.get_or_init(body);
        self.replies.respond(request)
    }
}

/// One turn over `history_tokens` with `rounds` cheap tool rounds. Replies are
/// instant, so request-to-request time is the runtime's own.
async fn round_assembly(history_tokens: usize, rounds: usize) -> Value {
    let call = |i| openai_tool_call(0, &format!("call_{i}"), "search_agents", json!({}));
    let mut bodies: Vec<_> = (0..rounds)
        .map(|i| openai_chat_sse("looking", &[call(i)]))
        .collect();
    bodies.push(openai_chat_sse("done", &[]));
    let (arrivals, first) = (Arc::new(Mutex::new(Vec::new())), Arc::default());
    let server = MockServer::builder()
        .disable_request_recording()
        .start()
        .await;
    Mock::given(method("POST"))
        .respond_with(Clocked {
            replies: InOrder::new(bodies),
            arrivals: arrivals.clone(),
            first: Arc::clone(&first),
        })
        .mount(&server)
        .await;

    let mut config = test_config();
    config.context.max_tokens = 1_000_000;
    config.context.compact_threshold = 900_000;
    let (_, state) = test_app_with_config_and_state(config).await;
    let agent = create_test_agent(&state.pool, "round", None).await;
    let row = words(ROW_TOKENS);
    let rows = history_tokens / ROW_TOKENS;
    for i in 0..rows {
        let role = [ChatRole::User, ChatRole::Assistant][i % 2].clone();
        say(&state.pool, &agent.id, role, &row).await;
    }
    create_test_message(&state.pool, &agent.id, "go").await;

    let ctx = test_executor(&state, "openai::gpt-4o", &format!("{}/v1/", server.uri()));
    let (_interrupt, rx) = tokio::sync::watch::channel(None);
    let started = Instant::now();
    ctx.execute(agent, rx).await.expect("turn");
    let turn = started.elapsed();

    let arrivals = arrivals.lock().unwrap();
    assert_eq!(arrivals.len(), rounds + 1, "one request per round");
    let first = first.get().unwrap();
    assert_eq!(first.matches(&row).count(), rows, "all history was sent");
    let gaps = arrivals.windows(2).map(|pair| pair[1] - pair[0]);
    json!({
        "history_tokens": history_tokens,
        "request_bytes": first.len(),
        "first_request_ms": ms(arrivals[0] - started),
        "round_ms": summary(gaps.collect()),
        "turn_ms": ms(turn),
    })
}

/// Processor time used so far by every thread of this process.
fn cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid timespec for the call to fill.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    assert_eq!(rc, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// `agents` messages landing together, each on `history_tokens` of history,
/// twice: the first turns of a process, then the next ones. The provider
/// answers none until every agent has asked it; `cpu_s` covers the whole turns.
async fn turn_starts(agents: usize, history_tokens: usize) -> Value {
    let text = words(ROW_TOKENS);
    let crowd = Crowd::new(agents, history_tokens / ROW_TOKENS, &text).await;
    let mut run = json!({ "agents": agents, "history_tokens": history_tokens });
    for turn in ["first_turns", "next_turns"] {
        let mut events = crowd.state.events.subscribe();
        let dispatched = tokio::spawn(async move {
            let mut dispatched = Vec::new();
            while dispatched.len() < agents {
                let event = events.recv().await.unwrap();
                if matches!(event, SystemEvent::AgentStatusChanged { status, .. } if status == "executing")
                {
                    dispatched.push(Instant::now());
                }
            }
            dispatched
        });
        let cpu = cpu_time();
        let burst = crowd.burst().await;
        let cpu = cpu_time() - cpu;
        let dispatched = dispatched.await.unwrap().into_iter();
        run[turn] = json!({
            "dispatch_ms": summary(dispatched.map(|at| at - burst.started).collect()),
            "first_request_ms": summary(burst.requests),
            "timer_ms": summary(burst.timers),
            "health_ms": summary(burst.health),
            "cpu_s": cpu.as_secs_f64(),
        });
    }
    run
}

/// `writers` agents appending history rows at once, as concurrent turns do,
/// beside one reader sharing their pool.
async fn commit_throughput(writers: usize, commits: usize) -> Value {
    let dir = disk_dir();
    let pool = file_pool(dir.path()).await;
    let mut agents = Vec::new();
    for i in 0..writers {
        agents.push(create_test_agent(&pool, &format!("writer-{i}"), None).await);
    }
    let watched = agents[0].id.clone();
    let row = ChatMessage::assistant(words(100));
    let each = commits / writers;
    tokio::spawn(db::run_checkpointer(pool.clone()));

    let started = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for agent in agents {
        let (pool, row) = (pool.clone(), row.clone());
        tasks.spawn(async move {
            let append = || db::append_history_message(&pool, &agent.id, &row, None, Some("self"));
            timed(each, append).await
        });
    }
    let writes = tasks.join_all();
    tokio::pin!(writes);
    let mut reads = Vec::new();
    let written = loop {
        let read = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            timed(1, || db::get_agent(&pool, &watched)).await
        };
        tokio::select! {
            written = &mut writes => break written,
            read = read => reads.extend(read),
        }
    };
    let wall = started.elapsed().as_secs_f64();
    let written: Vec<_> = written.into_iter().flatten().collect();
    json!({
        "writers": writers,
        "commits_per_s": (written.len() as f64 / wall).round(),
        "commit_ms": summary(written),
        "read_ms": summary(reads),
    })
}

/// A long-lived canvas: `idle` live agents, `forks` terminated forks of them
/// and `messages` processed messages, every fourth linked to a callback.
async fn seed_canvas(pool: &SqlitePool, idle: usize, forks: usize, messages: usize) {
    let numbers = |n| {
        format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})")
    };
    let agents = "INSERT INTO agents (id, title, status, last_activity, created_at, \
                  ephemeral_parent_id)";
    for statement in [
        format!(
            "{} {agents} SELECT 'idle-' || i, 'idle-' || i, 'idle', 0, 0, NULL FROM n",
            numbers(idle)
        ),
        format!(
            "{} {agents} SELECT 'fork-' || i, 'fork', 'terminated', 0, 0, \
             'idle-' || (1 + i % {idle}) FROM n",
            numbers(forks)
        ),
        format!(
            "{} INSERT INTO messages \
             (id, to_agent, msg_type, payload, callback_id, processed, created_at) \
             SELECT 'message-' || i, 'fork-' || (1 + i % {forks}), 'standard', 'seeded', \
             CASE WHEN i % 4 = 0 THEN 'old-callback-' || i END, 1, 0 FROM n",
            numbers(messages)
        ),
    ] {
        exec(pool, &statement, &[]).await;
    }
}

/// Every scan the dispatcher makes with no work, plus the ones of its
/// once-a-minute worker. `poll_ms` sums them, an upper bound: a poll scans
/// triggers only when one is due, and ready agents only when woken. Package
/// notices and the process sweep, which reads the host's process table, are
/// left out.
async fn idle_tick(idle: usize, forks: usize, messages: usize) -> Value {
    let dir = disk_dir();
    let pool = file_pool(dir.path()).await;
    seed_canvas(&pool, idle, forks, messages).await;
    let mut config = test_config();
    config.workspace.root = dir.path().join("workspace").display().to_string();
    config.workspace.enabled = true;
    let config = Arc::new(config);
    let events = EventBus::channel(64).0;
    let watcher = saturn::watcher::WatcherRuntime::new();
    let sandbox = Arc::new(saturn::tools::sandbox::SandboxPolicy::default());
    let (key, interrupts) = (test_credential_key(), empty_interrupt_map());

    let scheduler = || saturn::scheduler::tick(&pool, &events, &interrupts, &config.workspace);
    let watchers = || watcher.tick(&pool, &events, &config, &sandbox, &key, &interrupts);
    let pins = || saturn::tool_catalog::detach_inactive(&pool, &config.paths.canvas_id);
    let packages = || saturn::tool_catalog::reclaim(&pool);
    let workspaces = || saturn::lifecycle::retry_terminated_workspaces(&pool, &config.workspace);
    let ready = db::list_ready_agent_candidates(&pool).await.unwrap();
    assert!(ready.is_empty(), "the seeded canvas must be at rest");

    let polls = 50;
    let scans = [
        ("schedules", timed(polls, scheduler).await),
        ("watchers", timed(polls, watchers).await),
        (
            "expiry",
            timed(polls, || db::list_agents_for_termination(&pool, 0)).await,
        ),
        (
            "workstreams",
            timed(polls, || db::list_idle_workstreams(&pool)).await,
        ),
        (
            "pings",
            timed(polls, || db::list_agents_needing_callback_ping(&pool, 300)).await,
        ),
        (
            "ready",
            timed(polls, || db::list_ready_agent_candidates(&pool)).await,
        ),
    ];
    let whole = (0..polls).map(|i| scans.iter().map(|(_, samples)| samples[i]).sum());
    let mut run = json!({
        "idle_agents": idle,
        "terminated_forks": forks,
        "messages": messages,
        "poll_ms": summary(whole.collect()),
        "minute_ms": {
            "pins": summary(timed(5, pins).await),
            "packages": summary(timed(5, packages).await),
            "workspaces": summary(timed(5, workspaces).await),
        },
    });
    for (scan, samples) in scans {
        run["scans_ms"][scan] = summary(samples)["p50"].clone();
    }
    run
}

/// Answering `callbacks` asks one by one, each delivered to its asker's inbox.
async fn callback_fulfil(messages: usize, callbacks: usize) -> Value {
    let dir = disk_dir();
    let pool = file_pool(dir.path()).await;
    seed_canvas(&pool, 300, 1_000, messages).await;
    let asker = MessageSender::Agent("idle-1".into());
    let responder = MessageSender::Agent("idle-2".into());
    let interrupts = empty_interrupt_map();
    let mut samples = Vec::new();
    for _ in 0..callbacks {
        let callback = ask_callback(&pool, &asker, Some("idle-2"), 30, "status?").await;
        let delivery = db::CallbackInboxDelivery {
            sender: &responder,
            recipient: "idle-1",
            payload: "done",
            workstream: None,
            attachments: None,
        };
        let started = Instant::now();
        let answer = db::publish_callback_answer(
            &pool,
            &callback.id,
            "done",
            Some(delivery),
            &interrupts,
            None,
        );
        assert!(answer.await.unwrap().is_some(), "callback was pending");
        samples.push(started.elapsed());
    }
    json!({ "messages": messages, "fulfil_ms": summary(samples) })
}

#[tokio::test]
async fn every_benchmark_runs_at_a_tiny_size() {
    assert_eq!(
        saturn::context::count_tokens(&words(ROW_TOKENS)),
        ROW_TOKENS
    );
    let rounds = round_assembly(1_000, 2).await;
    assert_eq!(rounds["round_ms"]["n"], 2, "{rounds}");
    let starts = turn_starts(2, 1_000).await;
    assert_eq!(starts["next_turns"]["dispatch_ms"]["n"], 2, "{starts}");
    let commits = commit_throughput(2, 10).await;
    assert_eq!(commits["commit_ms"]["n"], 10, "{commits}");
    let tick = idle_tick(3, 10, 40).await;
    assert!(tick["scans_ms"]["ready"].is_f64(), "{tick}");
    assert_eq!(tick["minute_ms"]["packages"]["n"], 5, "{tick}");
    let fulfil = callback_fulfil(40, 2).await;
    assert_eq!(fulfil["fulfil_ms"]["n"], 2, "{fulfil}");
}

/// Benchmarks are no-ops unless opted in; the CI shard runs every listed test.
fn enabled() -> bool {
    std::env::var_os("SATURN_SCALE_BENCH").is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn round_assembly_by_transcript_size() {
    if !enabled() {
        return;
    }
    // Pays the tokenizer's one-time setup outside the measured runs.
    round_assembly(ROW_TOKENS, 1).await;
    let mut runs = Vec::new();
    for history_tokens in [20_000, 80_000, 136_000] {
        runs.push(round_assembly(history_tokens, 20).await);
    }
    report("round_assembly", runs);
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_starts_by_agent_count() {
    if !enabled() {
        return;
    }
    round_assembly(ROW_TOKENS, 1).await;
    let mut runs = Vec::new();
    for agents in [1, 50, 300] {
        runs.push(turn_starts(agents, 80_000).await);
    }
    report("turn_starts", runs);
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_throughput_by_writer_count() {
    if !enabled() {
        return;
    }
    let mut runs = Vec::new();
    for writers in [1, 10, 50, 300] {
        runs.push(commit_throughput(writers, 6_000).await);
    }
    report("commit_throughput", runs);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_tick_by_canvas_age() {
    if !enabled() {
        return;
    }
    let mut runs = Vec::new();
    for (forks, messages) in [(1_000, 10_000), (50_000, 500_000)] {
        runs.push(idle_tick(300, forks, messages).await);
    }
    report("idle_tick", runs);
}

#[tokio::test(flavor = "multi_thread")]
async fn callback_fulfil_by_message_count() {
    if !enabled() {
        return;
    }
    let mut runs = Vec::new();
    for messages in [10_000, 500_000] {
        runs.push(callback_fulfil(messages, 200).await);
    }
    report("callback_fulfil", runs);
}
