//! Dispatcher wake-ups. Most tests poll once a minute, so anything that
//! happens within [`PROMPT`] was woken rather than polled.

use axum::http::{Method, StatusCode};
use saturn::api::AppState;
use saturn::config::Config;
use saturn::db::{self, Agent, AgentStatus};
use saturn::events::SystemEvent;
use serde_json::json;
use sqlx::SqlitePool;
use std::ffi::{c_int, c_uint, c_void, CStr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;
use tokio::task::JoinHandle;
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

use crate::common::{
    agent_row, create_test_agent, create_test_callback, create_test_message, drain, exec, fork,
    llm_requests, openai_chat_sse, openai_tool_call, scalar, test_config, test_executor,
    wait_until, Api, WAIT_DEADLINE,
};
use crate::support::{app_as, attached_integration, dispatcher_deps};

const MODEL: &str = "openai::gpt-4o";
const MINUTE: u64 = 60_000;
const PROMPT: Duration = Duration::from_secs(15);

type Statements = Arc<Mutex<Vec<String>>>;

extern "C" fn record_statement(
    _: c_uint,
    log: *mut c_void,
    _: *mut c_void,
    sql: *mut c_void,
) -> c_int {
    // SAFETY: `log` is the leaked `Statements`; `sql` is SQLite's C string.
    let (log, sql) = unsafe { (&*(log as *const Statements), CStr::from_ptr(sql.cast())) };
    let sql = sql.to_string_lossy().into_owned();
    log.lock().unwrap().push(sql);
    0
}

/// Records every statement the pool's single connection runs from here on.
async fn trace_statements(pool: &SqlitePool) -> Statements {
    let log = Statements::default();
    let leaked: *mut Statements = Box::leak(Box::new(log.clone()));
    let mut conn = pool.acquire().await.unwrap();
    let mut handle = conn.lock_handle().await.unwrap();
    // SAFETY: live handle, locked for the call; `leaked` is never freed.
    let rc = unsafe {
        libsqlite3_sys::sqlite3_trace_v2(
            handle.as_raw_handle().as_ptr(),
            libsqlite3_sys::SQLITE_TRACE_STMT as c_uint,
            Some(record_statement),
            leaked.cast(),
        )
    };
    assert_eq!(rc, libsqlite3_sys::SQLITE_OK);
    log
}

fn count(log: &Statements, needle: &str) -> usize {
    let log = log.lock().unwrap();
    log.iter().filter(|sql| sql.contains(needle)).count()
}

fn ready_scans(log: &Statements) -> usize {
    count(log, "AS user_priority")
}

struct Rig {
    api: Api,
    state: AppState,
    server: MockServer,
    log: Statements,
    dispatcher: JoinHandle<()>,
}

/// A running dispatcher with `cap` slots that has already scanned an empty
/// inbox. The provider answers its nth request (from 0) with `reply(n)`.
async fn start(
    mut config: Config,
    cap: usize,
    agents: usize,
    reply: impl Fn(usize) -> ResponseTemplate + Send + Sync + 'static,
) -> (Rig, Vec<Agent>) {
    config.dispatcher.idle_timeout_secs = 0;
    config.tools.scout_interval_turns = 0;
    config.skills.scout.enabled = false;
    let (api, state) = app_as(config.clone(), "test_user").await;
    let mut rows = Vec::new();
    for n in 0..agents {
        rows.push(create_test_agent(&state.pool, &format!("agent {n}"), None).await);
    }
    exec(&state.pool, "UPDATE agents SET model = ?", &[MODEL]).await;
    state.dispatcher_cap.store(cap, Ordering::Relaxed);
    let next = AtomicUsize::new(0);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| reply(next.fetch_add(1, Ordering::SeqCst)))
        .mount(&server)
        .await;
    let ctx = test_executor(&state, MODEL, &format!("{}/", server.uri()));
    let log = trace_statements(&state.pool).await;
    let deps = dispatcher_deps(&state, &ctx, config);
    let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
    wait_until("the first scan", WAIT_DEADLINE, || async {
        ready_scans(&log) == 1
    })
    .await;
    let rig = Rig {
        api,
        state,
        server,
        log,
        dispatcher,
    };
    (rig, rows)
}

impl Rig {
    async fn send(&self, to: &Agent) {
        let uri = format!("/api/v1/agents/{}/inbox", to.id);
        let sent = self.api.post(&uri, json!({"payload": "work"})).await;
        sent.is(StatusCode::CREATED);
    }

    /// Call once every turn is idle: cancelling an in-flight query on the
    /// single-connection :memory: pool can discard the database.
    async fn stop(self) {
        self.dispatcher.abort();
        let _ = self.dispatcher.await;
    }
}

fn polling_every(ms: u64) -> Config {
    let mut config = test_config();
    config.dispatcher.poll_interval_ms = ms;
    config.skills.enabled = false;
    config
}

fn says(text: &str) -> ResponseTemplate {
    sse(openai_chat_sse(text, &[]))
}

fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// Waits until `agent` turns `status`; panics after [`PROMPT`].
async fn reaches(rx: &mut Receiver<SystemEvent>, agent: &Agent, status: AgentStatus) {
    let what = format!("{} never turned {status:?}", agent.title);
    tokio::time::timeout(PROMPT, async {
        loop {
            if let SystemEvent::AgentStatusChanged { id, status: now } = rx.recv().await.unwrap() {
                if id == agent.id && now == status.as_str() {
                    return;
                }
            }
        }
    })
    .await
    .expect(&what);
}

#[tokio::test]
async fn a_new_message_is_dispatched_at_once() {
    let (rig, agents) = start(polling_every(MINUTE), 5, 9, |_| says("done")).await;
    let mut latencies = Vec::new();
    for agent in &agents {
        let mut rx = rig.state.events.subscribe();
        let sent = Instant::now();
        rig.send(agent).await;
        reaches(&mut rx, agent, AgentStatus::Executing).await;
        latencies.push(sent.elapsed());
        reaches(&mut rx, agent, AgentStatus::Idle).await;
    }
    latencies.sort();
    let median = latencies[latencies.len() / 2];
    assert!(median < Duration::from_millis(250), "{latencies:?}");
    rig.stop().await;
}

/// A turn end and a raised cap each hand a waiting agent its slot; a resume
/// picks up what queued during the pause.
#[tokio::test]
async fn freed_slots_and_resume_dispatch_waiting_work() {
    let delays = [500, 5_000, 0, 0];
    let reply = move |n: usize| says("done").set_delay(Duration::from_millis(delays[n]));
    let (rig, agents) = start(polling_every(MINUTE), 1, 4, reply).await;
    let [first, second, third, paused] = agents.as_slice() else {
        unreachable!()
    };
    let pool = &rig.state.pool;
    let mut rx = rig.state.events.subscribe();

    rig.send(first).await;
    reaches(&mut rx, first, AgentStatus::Executing).await;
    rig.send(second).await;
    reaches(&mut rx, first, AgentStatus::Idle).await;
    reaches(&mut rx, second, AgentStatus::Executing).await;

    rig.send(third).await;
    let scans = ready_scans(&rig.log);
    wait_until("a scan at the cap", WAIT_DEADLINE, || async {
        ready_scans(&rig.log) > scans
    })
    .await;
    assert_eq!(agent_row(pool, &third.id).await.status, AgentStatus::Idle);
    let cap = "/api/v1/settings/dispatcher-cap";
    let raised = rig.api.post(cap, json!({"value": 2})).await;
    raised.is(StatusCode::NO_CONTENT);
    reaches(&mut rx, third, AgentStatus::Executing).await;
    let still = agent_row(pool, &second.id).await.status;
    assert_eq!(
        still,
        AgentStatus::Executing,
        "the cap made room, not a turn end"
    );
    reaches(&mut rx, second, AgentStatus::Idle).await;

    let control = |action| format!("/api/v1/dispatcher/{action}");
    rig.api
        .call(Method::POST, &control("pause"), None)
        .await
        .ok();
    rig.send(paused).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(agent_row(pool, &paused.id).await.status, AgentStatus::Idle);
    rig.api
        .call(Method::POST, &control("resume"), None)
        .await
        .ok();
    reaches(&mut rx, paused, AgentStatus::Executing).await;
    reaches(&mut rx, paused, AgentStatus::Idle).await;
    rig.stop().await;
}

/// The failure notice is an inbox insert that announces no `MessageSent`.
#[tokio::test]
async fn clearing_a_queued_request_wakes_its_asker_with_the_notice() {
    let (rig, agents) = start(polling_every(MINUTE), 5, 2, |_| says("noted")).await;
    let [asker, target] = agents.as_slice() else {
        unreachable!()
    };
    let sender = db::MessageSender::Agent(asker.id.clone());
    // Written without an event, so the target stays queued.
    let normal = db::Urgency::Normal;
    let ask = db::create_callback_request_message(
        &rig.state.pool,
        &sender,
        &target.id,
        30,
        None,
        normal,
        "work",
        None,
    );
    ask.await.unwrap();
    let mut rx = rig.state.events.subscribe();
    let uri = format!("/api/v1/agents/{}/inbox/clear", target.id);
    let cleared = rig.api.call(Method::POST, &uri, None).await.ok();
    assert_eq!(cleared["callbacks_failed"], 1);
    reaches(&mut rx, asker, AgentStatus::Executing).await;
    reaches(&mut rx, asker, AgentStatus::Idle).await;
    rig.stop().await;
}

/// A watcher that gives up queues its owner a notice and announces only its
/// own status change. The fallback scan comes long after [`PROMPT`].
#[tokio::test]
async fn a_watcher_polls_on_time_and_its_auto_disable_wakes_the_owner() {
    let (rig, agents) = start(polling_every(3_000), 5, 1, |_| says("noted")).await;
    let (pool, owner) = (&rig.state.pool, &agents[0]);
    let mut rx = rig.state.events.subscribe();
    let config = json!({
        "poll_command": "true",
        "interval_seconds": 30,
        "on_fire_message": "{stdout}",
        "consecutive_errors": 19,
        // A reserved name fails the poll before it needs a shell.
        "credential_refs": [{"name": "HOME", "source_credential_name": "any"}],
    });
    let watcher = attached_integration(pool, &owner.id, "watcher", "flaky", config).await;
    let now = chrono::Utc::now().timestamp();
    db::set_integration_next_fire_at(pool, &watcher.id, now)
        .await
        .unwrap();
    reaches(&mut rx, owner, AgentStatus::Executing).await;
    let disabled = db::get_integration(pool, &watcher.id).await.unwrap();
    assert_eq!(disabled.unwrap().config["enabled"], false);
    reaches(&mut rx, owner, AgentStatus::Idle).await;
    let requests = format!("{:?}", llm_requests(&rig.server).await);
    assert!(requests.contains("watcher-auto-disabled:"), "{requests}");
    rig.stop().await;
}

/// The first failed ask wakes the loop while the other forks, each holding
/// the same notice, still wait for the cascade to end them.
#[tokio::test]
async fn a_dead_askers_idle_forks_are_ended_rather_than_dispatched() {
    let (rig, agents) = start(polling_every(MINUTE), 9, 1, |_| says("late")).await;
    let (state, asker) = (&rig.state, &agents[0]);
    let mut forks = Vec::new();
    for n in 0..8 {
        let fork = fork(&state.pool, &format!("fork {n}"), asker, None).await;
        let ask = create_test_callback(&state.pool, &asker.id, Some(&fork.id), 60).await;
        db::set_agent_spawn_callback_id(&state.pool, &fork.id, &ask.id)
            .await
            .unwrap();
        forks.push(fork);
    }
    let mut rx = state.events.subscribe();
    let workspace = &state.config.workspace;
    let ended = saturn::lifecycle::terminate(
        &state.pool,
        &state.events,
        workspace,
        &state.interrupt_map,
        &asker.id,
        "test",
    );
    assert_eq!(ended.await.unwrap().outgoing_asks_failed, forks.len());
    for fork in &forks {
        let status = agent_row(&state.pool, &fork.id).await.status;
        assert_eq!(status, AgentStatus::Terminated, "{}", fork.title);
    }
    for event in drain(&mut rx) {
        if let SystemEvent::AgentStatusChanged { status, .. } = event {
            assert_eq!(status, AgentStatus::Terminated.as_str());
        }
    }
    assert!(llm_requests(&rig.server).await.is_empty());
    rig.stop().await;
}

/// Each agent asks the next, so the first failed ask wakes the loop while
/// most of the canvas is still to be cleared.
#[tokio::test]
async fn clear_all_sweeps_its_failure_notices_before_they_start_a_turn() {
    let (rig, agents) = start(polling_every(MINUTE), 20, 20, |_| says("done")).await;
    let pool = &rig.state.pool;
    for (asker, responder) in agents.iter().zip(agents.iter().cycle().skip(1)) {
        create_test_callback(pool, &asker.id, Some(&responder.id), 60).await;
    }
    // Past the rest between scans, so that a wake-up is acted on at once.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let uri = "/api/v1/agents/clear-all";
    let cleared = rig.api.call(Method::POST, uri, None).await.ok();
    assert_eq!(cleared["outbound_callbacks_failed"], 20, "{cleared}");
    assert_eq!(cleared["messages_deleted_total"], 20, "{cleared}");

    let mut rx = rig.state.events.subscribe();
    rig.send(&agents[0]).await;
    reaches(&mut rx, &agents[0], AgentStatus::Idle).await;
    let requests = llm_requests(&rig.server).await;
    assert_eq!(requests.len(), 1, "only the new message starts a turn");
    rig.stop().await;
}

/// A stopped agent rests for a poll interval, which lets the revert that
/// stopped it drop its queued message before that starts another turn.
#[tokio::test]
async fn a_revert_clears_the_inbox_before_the_stopped_agent_is_redispatched() {
    let reply = |_| says("late").set_delay(Duration::from_secs(20));
    let (rig, agents) = start(polling_every(500), 5, 1, reply).await;
    let agent = &agents[0];
    rig.send(agent).await;
    wait_until("the provider request", WAIT_DEADLINE, || async {
        llm_requests(&rig.server).await.len() == 1
    })
    .await;
    rig.send(agent).await;
    let first: i64 = scalar(
        &rig.state.pool,
        "SELECT MIN(seq) FROM agent_history WHERE agent_id = ?",
        &[&agent.id],
    )
    .await;
    let uri = format!("/api/v1/agents/{}/revert", agent.id);
    let reverted = rig.api.post(&uri, json!({"from_seq": first})).await.ok();
    assert_eq!(reverted["inbox_cleared"], 1, "{reverted}");
    assert_eq!(llm_requests(&rig.server).await.len(), 1);
    rig.stop().await;
}

/// The loop sleeps no longer than the earliest `next_fire_at`.
#[tokio::test]
async fn an_upcoming_schedule_fires_on_time() {
    let (api, state) = app_as(test_config(), "test_user").await;
    let agent = create_test_agent(&state.pool, "scheduled", None).await;
    let config = json!({"oneshot": true, "message": "due", "ephemeral": false});
    let schedule = attached_integration(&state.pool, &agent.id, "schedule", "due", config).await;
    let due = chrono::Utc::now().timestamp() + 2;
    db::set_integration_next_fire_at(&state.pool, &schedule.id, due)
        .await
        .unwrap();
    let ctx = test_executor(&state, MODEL, "http://127.0.0.1:1/");
    state.dispatcher_cap.store(0, Ordering::Relaxed);
    let mut rx = state.events.subscribe();
    let deps = dispatcher_deps(&state, &ctx, polling_every(MINUTE));
    let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
    let fired = tokio::time::timeout(PROMPT, async {
        loop {
            if let SystemEvent::TriggerFired { at, .. } = rx.recv().await.unwrap() {
                return at;
            }
        }
    })
    .await
    .expect("the schedule waited for the next poll");
    assert!((due..due + 5).contains(&fired), "due {due}, fired {fired}");
    let deleted = db::get_integration(&state.pool, &schedule.id);
    assert!(deleted.await.unwrap().is_none());
    drop(api);
    dispatcher.abort();
    let _ = dispatcher.await;
}

/// The caller holds the only slot until it parks for its fork, then sleeps
/// until the fork's answer wakes it.
#[tokio::test]
async fn a_blocking_skill_runs_and_returns_without_a_poll() {
    let skills = tempfile::tempdir().unwrap();
    let mut config = polling_every(MINUTE);
    config.skills.enabled = true;
    config.skills.sync_poll_interval_ms = MINUTE;
    config.skills.dir = skills.path().display().to_string();
    let args = json!({"name": "tidy", "mode": "isolated"});
    let call = openai_tool_call(0, "c1", "use_skill", args);
    let replies = [
        openai_chat_sse("", &[call]),
        openai_chat_sse("all tidy", &[]),
        openai_chat_sse("done", &[]),
    ];
    let reply = move |n: usize| sse(replies[n].clone());
    let (rig, agents) = start(config, 1, 1, reply).await;
    let tidy = json!({"name": "tidy", "description": "Tidies.", "body": "Just tidy up."});
    let created = rig.api.post("/api/v1/skills", tidy).await;
    created.is(StatusCode::CREATED);

    let mut rx = rig.state.events.subscribe();
    rig.send(&agents[0]).await;
    reaches(&mut rx, &agents[0], AgentStatus::Idle).await;
    let requests = llm_requests(&rig.server).await;
    let last = requests.last().unwrap()["messages"].as_array().unwrap();
    let result = last.last().unwrap()["content"].to_string();
    assert_eq!(requests.len(), 3, "caller, fork, caller: {result}");
    assert!(result.contains("all tidy"), "{result}");
    rig.stop().await;
}

/// Inserted behind the event bus's back, so nothing wakes the loop.
#[tokio::test]
async fn a_missed_wake_up_is_served_by_the_fallback_scan() {
    let (rig, agents) = start(polling_every(20), 5, 1, |_| says("done")).await;
    let pool = &rig.state.pool;
    let message = create_test_message(pool, &agents[0].id, "work").await;
    wait_until("the fallback scan", WAIT_DEADLINE, || async {
        let row = db::get_message(pool, &message.id).await.unwrap().unwrap();
        row.processed && agent_row(pool, &agents[0].id).await.status == AgentStatus::Idle
    })
    .await;
    rig.stop().await;
}

/// Every send wakes the loop, which has no slot to give; only a user's
/// priority message passes the cap.
#[tokio::test]
async fn a_burst_at_a_full_cap_is_served_by_few_scans() {
    let reply = |n| says("done").set_delay(Duration::from_secs(if n == 0 { 5 } else { 0 }));
    let (rig, agents) = start(polling_every(MINUTE), 1, 100, reply).await;
    let (busy, waiting) = agents.split_first().unwrap();
    let mut rx = rig.state.events.subscribe();
    rig.send(busy).await;
    reaches(&mut rx, busy, AgentStatus::Executing).await;

    let (before, started) = (ready_scans(&rig.log), Instant::now());
    for agent in waiting {
        rig.send(agent).await;
    }
    let scans = ready_scans(&rig.log) - before;
    let limit = started.elapsed().as_millis() as usize / 25 + 1;
    assert!((1..=limit).contains(&scans), "{scans} scans, limit {limit}");

    let mut rx = rig.state.events.subscribe();
    let uri = format!("/api/v1/agents/{}/priority", waiting[0].id);
    let sent = rig.api.post(&uri, json!({"payload": "now"})).await;
    sent.is(StatusCode::CREATED);
    reaches(&mut rx, &waiting[0], AgentStatus::Executing).await;
    let still = agent_row(&rig.state.pool, &busy.id).await.status;
    assert_eq!(still, AgentStatus::Executing, "the cap is still full");
    let pause = "/api/v1/dispatcher/pause";
    rig.api.call(Method::POST, pause, None).await.ok();
    reaches(&mut rx, busy, AgentStatus::Idle).await;
    rig.stop().await;
}

/// Maintenance keeps its poll cadence; the ready scan rests between fallbacks.
#[tokio::test]
async fn an_idle_loop_scans_only_at_the_fallback_rate() {
    let (rig, _) = start(polling_every(100), 5, 20, |_| says("done")).await;
    rig.log.lock().unwrap().clear();
    let started = Instant::now();
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    let polls = started.elapsed().as_millis() as usize / 100;
    let (scans, passes) = (ready_scans(&rig.log), count(&rig.log, "MIN(next_fire_at)"));
    assert!((1..=polls / 10 + 1).contains(&scans), "{scans} scans");
    assert!((polls / 2..=polls + 1).contains(&passes), "{passes} passes");
    rig.stop().await;
}
