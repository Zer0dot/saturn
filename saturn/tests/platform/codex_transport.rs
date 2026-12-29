//! What the backend of a ChatGPT sign-in gets beside the request body, who
//! else must not get it, and what a token it refuses does to a turn.

use crate::common::{
    agent_row, create_test_agent, create_test_message, exec, fork, run_turn, say, scalar,
    sse_events, test_app_on_user_store, test_config, test_credential_key, test_executor,
    wait_until, WAIT_DEADLINE,
};
use crate::compaction_support::window;
use crate::support::{dispatcher_deps, proxied_client};
use genai::chat::ChatRole;
use saturn::api::auth_codex::CodexLoginState;
use saturn::api::AppState;
use saturn::approval::classifier::{communication_content_prompt, CallError};
use saturn::approval::{self, rules::Rules, Mode};
use saturn::codex_oauth::Endpoints;
use saturn::db::{self, Agent, AgentStatus, DEFAULT_CANVAS_ID};
use saturn::dispatcher::{finalize_terminal_outcome_with_binding, halt_message_for_error};
use saturn::events::SystemEvent;
use saturn::executor::ExecutorContext;
use saturn::interrupt::InterruptCause;
use saturn::user_store_sync::UserStoreSync;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[allow(clippy::duplicate_mod)]
#[path = "../support/codex.rs"]
mod codex;
use codex::{pinned_agent, provider, publish_custom_models, user_model, Login};

const GPT: &str = "openai_resp::gpt-5.6";
/// The same model on the API key.
const BARE_GPT: &str = "gpt-5.6";
const GATED: &str = "openai_resp::qwen";
const CHATGPT: &str = "chatgpt.com";
const SIGNED_OUT: &str = "ChatGPT sign-in expired. Reconnect Codex in Settings, then retry.";
const REFUSED: &str = "Provider returned HTTP 401: token_expired: The token has expired. \
                       (sign in again or update this provider's key)";

/// One model request, and the turn state its answer carried.
#[derive(Clone, Debug)]
struct Sent {
    host: String,
    token: String,
    account: Option<String>,
    session: Option<String>,
    state: Option<String>,
    body: String,
    given: Option<String>,
}

impl Sent {
    /// The headers only Codex may get.
    fn private(&self) -> [Option<&str>; 3] {
        [&self.account, &self.session, &self.state].map(|header| header.as_deref())
    }
}

type Change = Box<dyn FnOnce(&AppState) -> Option<ResponseTemplate> + Send>;

/// OpenAI's token endpoint, the Codex backend and every other provider.
struct Desk {
    state: Option<AppState>,
    /// The only access and refresh token that still work.
    access: String,
    refresh: String,
    /// Refresh requests so far.
    renewals: usize,
    /// Answers refresh requests instead.
    outage: Option<ResponseTemplate>,
    delay: Duration,
    /// How often a turn calls a tool before it answers.
    rounds: usize,
    /// Each runs when one more model request arrives, and may answer it.
    changes: VecDeque<Change>,
    sent: Vec<Sent>,
}

struct Backend(Arc<Mutex<Desk>>);

impl Respond for Backend {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut desk = self.0.lock().unwrap();
        if request.url.path() == "/oauth/token" {
            return desk.renew(&String::from_utf8_lossy(&request.body));
        }
        if request.method.as_str() == "GET" {
            let catalog = json!({"models": [{"slug": "gpt-5.6"}]});
            return ResponseTemplate::new(200).set_body_json(catalog);
        }
        let header = |name: &str| Some(request.headers.get(name)?.to_str().unwrap().to_owned());
        let auth = header("authorization").unwrap();
        desk.sent.push(Sent {
            host: request.url.host_str().unwrap().into(),
            token: auth.trim_start_matches("Bearer ").into(),
            account: header("chatgpt-account-id"),
            session: header("session-id"),
            state: header("x-codex-turn-state"),
            body: String::from_utf8(request.body.clone()).unwrap(),
            given: None,
        });
        if let Some(change) = desk.changes.pop_front() {
            if let Some(answer) = change(desk.state.as_ref().unwrap()) {
                return answer;
            }
        }
        let (at, access, rounds) = (desk.sent.len(), desk.access.clone(), desk.rounds);
        let sent = desk.sent.last_mut().unwrap();
        if sent.host == CHATGPT && sent.token != access {
            let error = json!({"code": "token_expired", "message": "The token has expired."});
            return ResponseTemplate::new(401).set_body_json(json!({ "error": error }));
        }
        let state = format!("state-{at}");
        sent.given = Some(state.clone());
        reply(&sent.body, rounds).insert_header("x-codex-turn-state", state.as_str())
    }
}

impl Desk {
    /// Takes the refresh token out of use, as OpenAI does.
    fn renew(&mut self, form: &str) -> ResponseTemplate {
        self.renewals += 1;
        let outage = self.outage.clone();
        if let Some(outage) = outage.filter(|_| form.contains(&self.refresh)) {
            return outage.set_delay(self.delay);
        }
        if !form.contains(&format!("refresh_token={}", self.refresh)) {
            let reused = json!({"error": "refresh_token_reused"});
            return ResponseTemplate::new(401).set_body_json(reused);
        }
        let next = self.renewals + 1;
        (self.access, self.refresh) = (format!("at-{next}"), format!("rt-{next}"));
        let tokens = json!({"access_token": self.access, "refresh_token": self.refresh,
            "expires_in": 3600});
        let answer = ResponseTemplate::new(200).set_body_json(tokens);
        answer.set_delay(self.delay)
    }
}

/// Text once a tool has answered `rounds` times, or where there are none, else
/// a call.
fn reply(body: &str, rounds: usize) -> ResponseTemplate {
    let body: Value = serde_json::from_str(body).unwrap();
    let items = body["input"].as_array().unwrap().iter().rev();
    let answered = items
        .take_while(|item| item["role"] != "user")
        .filter(|item| item["type"] == "function_call_output")
        .count();
    let done = body["tools"].as_array().is_none_or(Vec::is_empty) || answered == rounds;
    let item = match done {
        true => json!({"type": "message", "id": "msg", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": "done", "annotations": []}]}),
        false => call(answered, "search_agents", "{}"),
    };
    answer(item, body["stream"] == true)
}

fn call(id: usize, tool: &str, arguments: &str) -> Value {
    json!({"type": "function_call", "id": "fc", "call_id": format!("call_{id}"),
        "name": tool, "arguments": arguments, "status": "completed"})
}

fn answer(item: Value, streams: bool) -> ResponseTemplate {
    let response = json!({"id": "r", "status": "completed", "model": "m", "output": [item]});
    let answer = ResponseTemplate::new(200);
    if !streams {
        return answer.set_body_json(response);
    }
    let events = sse_events(&[
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": response}),
    ]);
    answer.set_body_raw(events, "text/event-stream")
}

/// A runtime signed in to ChatGPT as `acct-1`, with an OpenAI API key and a
/// gateway beside it.
struct World {
    dir: tempfile::TempDir,
    state: AppState,
    desk: Arc<Mutex<Desk>>,
    server: MockServer,
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config();
        config.skills.enabled = false;
        config.selfhost.codex_oauth = true;
        let store = dir.path().join("users.db");
        let (_, mut state) =
            test_app_on_user_store(config, dir.path(), &store, DEFAULT_CANVAS_ID).await;
        let server = MockServer::start().await;
        state.codex_login = CodexLoginState::with_endpoints(Endpoints {
            issuer: server.uri(),
            base_url: format!("{}/backend/", server.uri()),
        });
        state.user_store = UserStoreSync::for_state(&state).await.unwrap();
        let desk = Arc::new(Mutex::new(Desk {
            state: Some(state.clone()),
            access: "at-1".into(),
            refresh: "rt-1".into(),
            renewals: 0,
            outage: None,
            delay: Duration::ZERO,
            rounds: 1,
            changes: VecDeque::new(),
            sent: Vec::new(),
        }));
        let answer = Mock::given(any()).respond_with(Backend(desk.clone()));
        answer.mount(&server).await;
        let world = Self {
            dir,
            state,
            desk,
            server,
        };
        let pool = &world.state.pool;
        let id = provider(pool, "gate", GATE_URL, "openai_resp", Some("sk-gate")).await;
        user_model(pool, &id, "qwen", "qwen").await;
        world
            .sign_in(Login::sign_in("at-1", "rt-1", &["gpt-5.6"]))
            .await;
        world
    }

    async fn sign_in(&self, login: Login<'_>) {
        login.seed(&self.state.pool).await;
        publish_custom_models(&self.state).await;
    }

    fn desk(&self) -> MutexGuard<'_, Desk> {
        self.desk.lock().unwrap()
    }

    /// Codex refuses every token issued so far.
    fn expire(&self) {
        self.desk().access = "none".into();
    }

    /// Runs `change` when the next model request without one arrives.
    fn on_request(
        &self,
        change: impl FnOnce(&AppState) -> Option<ResponseTemplate> + Send + 'static,
    ) {
        self.desk().changes.push_back(Box::new(change));
    }

    async fn agent(&self) -> Agent {
        let title = uuid::Uuid::new_v4().to_string();
        create_test_agent(&self.state.pool, &title, None).await
    }

    /// An agent whose next turn on Codex, by the executor, starts with a reply
    /// or, if it `compacts`, with a summary of the conversation so far.
    async fn due(&self, compacts: bool) -> (Agent, ExecutorContext) {
        let (agent, mut ctx) = (self.agent().await, self.executor(GPT));
        if compacts {
            self.fill(&agent).await;
            ctx.context_config = window(200_000, 1_000, 100);
        }
        (agent, ctx)
    }

    /// Adds four long exchanges to the history of `agent`.
    async fn fill(&self, agent: &Agent) {
        let text = "lorem ipsum ".repeat(200);
        for _ in 0..4 {
            for role in [ChatRole::User, ChatRole::Assistant] {
                say(&self.state.pool, &agent.id, role, &text).await;
            }
        }
    }

    fn executor(&self, model: &str) -> ExecutorContext {
        ExecutorContext {
            client: proxied_client(&self.state, &self.server.uri()),
            config: self.state.config.clone(),
            reasoning_effort: Arc::new("high".into()),
            uploads_dir: self.dir.path().display().to_string(),
            ..test_executor(&self.state, model, "http://unused.invalid/")
        }
    }

    async fn sent_by(&self, work: impl Future) -> Vec<Sent> {
        let before = self.desk().sent.len();
        work.await;
        self.desk().sent[before..].to_vec()
    }

    /// The requests of one turn of `agent`, which calls a tool, then answers.
    async fn turn(&self, agent: &Agent, model: &str) -> Vec<Sent> {
        create_test_message(&self.state.pool, &agent.id, &marker(agent)).await;
        self.sent_by(run_turn(&self.executor(model), agent)).await
    }

    /// What a turn that fails tells the user, and its requests. Ends the turn
    /// as the dispatcher does.
    async fn failed_turn(&self, agent: &Agent, ctx: &ExecutorContext) -> (String, Vec<Sent>) {
        create_test_message(&self.state.pool, &agent.id, &marker(agent)).await;
        let (_interrupt, interrupts) = tokio::sync::watch::channel(None);
        let mut told = String::new();
        let turn = async {
            let error = ctx.execute(agent.clone(), interrupts).await.unwrap_err();
            told = halt_message_for_error(&error).unwrap();
            let state = &self.state;
            let halted = finalize_terminal_outcome_with_binding(
                &state.pool,
                &state.events,
                &state.config.workspace,
                &state.interrupt_map,
                &agent.id,
                agent.model.as_deref(),
                agent.model_tier.as_deref(),
                false,
                &error,
            );
            assert_eq!(halted.await, Some(true));
        };
        let sent = self.sent_by(turn).await;
        (told, sent)
    }

    /// Runs `turns`, whose first requests are all sent before the token they
    /// share can be renewed.
    async fn refused_together<T>(&self, turns: impl Iterator<Item: Future<Output = T>>) -> Vec<T> {
        let turns: Vec<_> = turns.collect();
        let lease = db::user_store::acquire_refresh_lease(&self.state.pool, "codex").await;
        let lease = lease.unwrap().expect("nobody renews yet");
        let expected = self.desk().sent.len() + turns.len();
        let release = async {
            // Renewals wait 75 seconds for the lease.
            wait_until("every first request", Duration::from_secs(60), || async {
                self.desk().sent.len() == expected
            })
            .await;
            lease.release().await;
        };
        tokio::join!(futures::future::join_all(turns), release).0
    }

    async fn compact(&self, agent: &Agent, model: &str) -> Vec<Sent> {
        self.fill(agent).await;
        let mut ctx = self.executor(model);
        ctx.context_config.compact_tail_tokens = 100;
        let compacted = async { ctx.compact(&agent.id, 5_000, None).await.unwrap() };
        self.sent_by(compacted).await
    }

    /// One verdict of the approval judge `model`.
    async fn judge(&self, model: &str) -> Vec<Sent> {
        let (verdict, sent) = self.ask_judge(model).await;
        verdict.unwrap();
        sent
    }

    async fn ask_judge(&self, model: &str) -> (Result<String, CallError>, Vec<Sent>) {
        let state = &self.state;
        let (judges, _) = saturn::executor::launch_classifiers(
            proxied_client(state, &self.server.uri()),
            state.provider_keys.clone(),
            state.models_overrides.clone(),
            state.model_context.clone(),
            state.discovered_models.clone(),
            state.config.clone(),
            state.tiers.clone(),
        );
        let judge = judges().resolve.unwrap()(model).unwrap();
        let mut verdict = Err(CallError::Empty);
        let ask = async { verdict = judge.complete(communication_content_prompt("hi")).await };
        let sent = self.sent_by(ask).await;
        (verdict, sent)
    }

    async fn stored_refresh_token(&self) -> String {
        let key = test_credential_key();
        let stored = db::get_codex_refresh_state(&self.state.pool, &key).await;
        stored.unwrap().unwrap().0
    }

    async fn needs_relogin(&self) -> bool {
        let auth = db::get_codex_auth(&self.state.pool).await.unwrap();
        auth.unwrap().refresh_failed
    }
}

const GATE_URL: &str = "https://gate.test/v1/";

/// Text only the conversation of `agent` and its forks hold.
fn marker(agent: &Agent) -> String {
    format!("message for {}", agent.id)
}

fn tokens(sent: &[Sent]) -> Vec<&str> {
    sent.iter().map(|sent| sent.token.as_str()).collect()
}

/// Each request of a turn returned the first state the turn was given.
#[track_caller]
fn assert_own_state(turn: &[Sent]) {
    let mut first = None;
    for sent in turn {
        assert_eq!(sent.state, first, "{turn:#?}");
        first = first.or(sent.given.clone());
    }
    assert!(first.is_some());
}

/// Points Codex's model at `token` of `account`.
fn switch_account(state: &AppState, token: &str, account: &str) {
    let mut overrides = state.models_overrides.write().unwrap();
    let entry = overrides.get_mut(GPT).unwrap();
    entry.resolved_key = Some(token.into());
    entry.account_id = Some(account.into());
}

#[tokio::test]
async fn only_codex_gets_the_account_of_its_token() {
    let world = World::new().await;
    let agent = world.agent().await;
    let session = Some(agent.id.as_str());
    let mut on_codex = world.turn(&agent, GPT).await;
    assert_eq!(on_codex.len(), 2);
    on_codex.extend(world.compact(&agent, GPT).await);
    for sent in &on_codex {
        assert_eq!((sent.host.as_str(), sent.token.as_str()), (CHATGPT, "at-1"));
        assert_eq!(sent.private()[..2], [Some("acct-1"), session]);
    }
    let judged = world.judge(GPT).await;
    assert_eq!(judged[0].private(), [Some("acct-1"), None, None]);

    for (model, host) in [(BARE_GPT, "api.openai.com"), (GATED, "gate.test")] {
        let mut elsewhere = world.turn(&agent, model).await;
        assert_eq!(elsewhere.len(), 2);
        elsewhere.extend(world.compact(&agent, model).await);
        elsewhere.extend(world.judge(model).await);
        for sent in &elsewhere {
            assert_eq!(sent.host, host);
            assert_eq!(sent.private(), [None; 3], "{host}");
        }
    }

    for account in [Some("acct-2"), None] {
        let login = Login::sign_in("at-2", "rt-2", &["gpt-5.6"]);
        world.sign_in(Login { account, ..login }).await;
        world.desk().access = "at-2".into();
        let mut sent = world.turn(&agent, GPT).await;
        sent.extend(world.judge(GPT).await);
        assert_eq!(tokens(&sent), ["at-2"; 3]);
        for sent in &sent {
            assert_eq!(sent.account.as_deref(), account);
        }
        // Nothing would tell a change between two unknown accounts.
        assert_eq!(sent[1].state.is_some(), account.is_some());
    }
}

#[tokio::test]
async fn a_turn_returns_the_first_state_it_was_given_and_no_other() {
    let world = World::new().await;
    let agent = world.agent().await;
    let pool = &world.state.pool;
    // Only the third request shows which of two states a turn keeps.
    world.desk().rounds = 2;
    let turn = world.turn(&agent, GPT).await;
    assert_eq!(turn.len(), 3);
    assert_own_state(&turn);

    // A fork's whole turn runs while the second request of its parent waits.
    let forked = fork(pool, "fork", &agent, None).await;
    create_test_message(pool, &forked.id, &marker(&forked)).await;
    let executor = world.executor(GPT);
    let (arrived, waiting) = tokio::sync::oneshot::channel();
    world.on_request(|_| None);
    world.on_request(|_| {
        arrived.send(()).unwrap();
        Some(ResponseTemplate::new(503).set_delay(Duration::from_secs(1)))
    });
    let beside = async {
        waiting.await.unwrap();
        run_turn(&executor, &forked).await;
    };
    let before = world.desk().sent.len();
    tokio::join!(world.turn(&agent, GPT), beside);
    let sent = world.desk().sent[before..].to_vec();
    let of_fork = |sent: &Sent| sent.body.contains(&marker(&forked));
    let (fork, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(of_fork);
    assert_eq!((fork.len(), parent.len()), (3, 4));
    assert_own_state(&fork);
    assert_own_state(&parent);
    assert_eq!(parent[1].body, parent[2].body);
    let session = Some(agent.id.clone());
    assert!(fork.iter().chain(&parent).all(|it| it.session == session));
}

#[tokio::test]
async fn turn_state_stays_with_the_destination_that_gave_it() {
    let world = World::new().await;
    let agent = world.agent().await;
    world.on_request(|state| {
        switch_account(state, "at-1", "acct-2");
        None
    });
    let sent = world.turn(&agent, GPT).await;
    let accounts: Vec<_> = sent.iter().map(|sent| sent.account.as_deref()).collect();
    assert_eq!(accounts, [Some("acct-1"), Some("acct-2")]);
    assert!(sent[0].given.is_some() && sent[1].state.is_none());

    // The model changes hands while its request is being retried.
    world.on_request(|state| {
        let mut overrides = state.models_overrides.write().unwrap();
        let gate = overrides[GATED].clone();
        overrides.insert(GPT.into(), gate);
        Some(ResponseTemplate::new(503))
    });
    let sent = world.turn(&agent, GPT).await;
    let hosts: Vec<_> = sent.iter().map(|sent| sent.host.as_str()).collect();
    assert_eq!(hosts, [CHATGPT, "gate.test", "gate.test"]);
    assert_eq!(sent[1].private(), [None; 3]);
    assert_eq!(sent[2].private(), [None; 3]);
}

/// The agent itself is on another provider, so no turn of its is refused.
#[tokio::test]
async fn a_refused_judge_asks_again_with_a_new_token() {
    let world = World::new().await;
    let agent = world.agent().await;
    let pool = &world.state.pool;
    let saved = approval::save_settings(pool, Mode::Auto, &Rules::default(), None).await;
    saved.unwrap();
    let mut ctx = world.executor(GATED);
    Arc::make_mut(&mut ctx.resolved_tiers).cheap = GPT.into();
    world.expire();
    let deploy = call(0, "bash", r#"{"command":"make deploy"}"#);
    world.on_request(|_| Some(answer(deploy, true)));
    create_test_message(pool, &agent.id, "ship it").await;
    let mut sent = world.sent_by(run_turn(&ctx, &agent)).await;
    sent.retain(|sent| sent.host == CHATGPT);
    assert_eq!(tokens(&sent), ["at-1", "at-2"]);
    assert_eq!(sent[0].body, sent[1].body);
    for sent in &sent {
        assert_eq!(sent.private(), [Some("acct-1"), None, None]);
    }
    assert_eq!(world.desk().renewals, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_refused_together_share_one_new_token_and_resend_their_bytes() {
    let world = World::new().await;
    world.expire();
    world.desk().delay = Duration::from_millis(300);
    let mut turns = Vec::new();
    for _ in 0..4 {
        let agent = world.agent().await;
        create_test_message(&world.state.pool, &agent.id, &marker(&agent)).await;
        turns.push((agent, world.executor(GPT)));
    }
    let runs = turns.iter().map(|(agent, ctx)| run_turn(ctx, agent));
    let sent = world.sent_by(world.refused_together(runs)).await;
    assert_eq!(world.desk().renewals, 1);
    for (agent, _) in &turns {
        let mut sent = sent.clone();
        sent.retain(|sent| sent.body.contains(&marker(agent)));
        assert_eq!(tokens(&sent), ["at-1", "at-2", "at-2"]);
        assert_eq!(sent[0].body, sent[1].body);
        assert_eq!(sent[0].private(), sent[1].private());
        assert_own_state(&sent);
    }
    assert_eq!(world.stored_refresh_token().await, "rt-2");

    let agent = world.agent().await;
    assert_eq!(tokens(&world.turn(&agent, GPT).await), ["at-2"; 2]);
    assert_eq!(world.desk().renewals, 1);
}

#[tokio::test]
async fn a_refused_summary_is_sent_again_with_a_new_token() {
    let world = World::new().await;
    let agent = world.agent().await;
    world.expire();
    let sent = world.compact(&agent, GPT).await;
    assert_eq!(tokens(&sent), ["at-1", "at-2"]);
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(world.desk().renewals, 1);
}

/// Even where it fails for a reason that says nothing about the next one.
#[tokio::test(flavor = "multi_thread")]
async fn turns_refused_together_share_a_renewal_that_fails() {
    let world = World::new().await;
    world.expire();
    world.desk().outage = Some(ResponseTemplate::new(503));
    world.desk().delay = Duration::from_secs(1);
    let ctx = world.executor(GPT);
    let agents = [
        world.agent().await,
        world.agent().await,
        world.agent().await,
    ];
    let turns = agents.iter().map(|agent| world.failed_turn(agent, &ctx));
    for (told, _) in world.refused_together(turns).await {
        assert_eq!(told, REFUSED);
    }
    let desk = world.desk();
    assert_eq!((desk.sent.len(), desk.renewals), (3, 1));
}

#[tokio::test]
async fn a_rejected_renewal_asks_for_a_new_sign_in() {
    for compacts in [false, true] {
        let world = World::new().await;
        let (agent, ctx) = world.due(compacts).await;
        let mut events = world.state.events.subscribe();
        world.expire();
        world.desk().refresh = "revoked".into();
        let (told, sent) = world.failed_turn(&agent, &ctx).await;
        assert_eq!(told, SIGNED_OUT);
        assert_eq!((sent.len(), world.desk().renewals), (1, 1));
        assert!(world.needs_relogin().await);
        let (mut announced, mut notices) = (0, Vec::new());
        while let Ok(event) = events.try_recv() {
            match event {
                SystemEvent::CodexAuthInvalidated {} => announced += 1,
                SystemEvent::AgentProviderError {
                    detail, retrying, ..
                } => notices.push((detail, retrying)),
                _ => {}
            }
        }
        assert_eq!(announced, 1);
        // A failed compaction has an event of its own instead.
        let detail = SIGNED_OUT.trim_end_matches('.');
        let expected = (!compacts).then(|| (detail.to_owned(), false));
        assert_eq!(notices, Vec::from_iter(expected));
        let row = format!("%[Provider error: {SIGNED_OUT} The turn could not be completed.]%");
        let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? AND message_json LIKE ?";
        let rows: i64 = scalar(&world.state.pool, sql, &[&agent.id, &row]).await;
        assert_eq!(rows, i64::from(!compacts));

        // The refresh token stays dead, so nothing asks for it again.
        let (told, sent) = world.failed_turn(&agent, &ctx).await;
        assert_eq!((told.as_str(), sent.len()), (SIGNED_OUT, 1));
        assert_eq!(world.desk().renewals, 1);

        world
            .sign_in(Login::sign_in("at-9", "rt-9", &["gpt-5.6"]))
            .await;
        world.desk().access = "at-9".into();
        assert_eq!(tokens(&world.turn(&agent, GPT).await), ["at-9"; 2]);
    }
}

#[tokio::test]
async fn a_refusal_that_no_new_token_ends_is_reported_once() {
    for compacts in [false, true] {
        let world = World::new().await;
        let (agent, ctx) = world.due(compacts).await;
        let expected = match compacts {
            true => format!(
                "History summary could not complete: LLM error: {REFUSED}; the queued message \
                 and history are retained. Resolve the reported provider or storage issue, then \
                 retry."
            ),
            false => REFUSED.into(),
        };

        // The issuer is down: that is no verdict on the sign-in.
        world.expire();
        world.desk().outage = Some(ResponseTemplate::new(503));
        let (told, sent) = world.failed_turn(&agent, &ctx).await;
        assert_eq!((&told, sent.len()), (&expected, 1));
        assert_eq!(world.desk().renewals, 1);
        assert!(!world.needs_relogin().await);

        // Codex also refuses the new token.
        let still = json!({"access_token": "at-2", "refresh_token": "rt-1", "expires_in": 3600});
        world.desk().outage = Some(ResponseTemplate::new(200).set_body_json(still));
        let (told, sent) = world.failed_turn(&agent, &ctx).await;
        assert_eq!(told, expected);
        assert_eq!(tokens(&sent), ["at-1", "at-2"]);
        assert_eq!(sent[0].body, sent[1].body);
        assert_eq!(world.desk().renewals, 2);
    }
}

#[tokio::test]
async fn a_token_that_another_runtime_renewed_is_used_as_it_is() {
    let world = World::new().await;
    let agent = world.agent().await;
    let pool = &world.state.pool;
    let lease = db::user_store::acquire_refresh_lease(pool, "codex").await;
    let lease = lease.unwrap().expect("nobody renews yet");
    world.expire();
    let elsewhere = async {
        wait_until("the refusal", WAIT_DEADLINE, || async {
            !world.desk().sent.is_empty()
        })
        .await;
        let saved = Login::refresh("at-7", "rt-7", None).save(pool).await;
        assert!(saved.unwrap().is_some());
        world.desk().access = "at-7".into();
        lease.release().await;
    };
    let (sent, ()) = tokio::join!(world.turn(&agent, GPT), elsewhere);
    assert_eq!(tokens(&sent), ["at-1", "at-7", "at-7"]);
    assert_eq!(world.desk().renewals, 0);
}

#[tokio::test]
async fn a_stop_ends_the_turn_but_not_the_renewal() {
    let world = World::new().await;
    let agent = world.agent().await;
    world.expire();
    world.desk().delay = Duration::from_secs(1);
    create_test_message(&world.state.pool, &agent.id, "go").await;
    let (interrupt, interrupts) = tokio::sync::watch::channel(None);
    let ctx = world.executor(GPT);
    let stop = async {
        wait_until("the renewal", WAIT_DEADLINE, || async {
            world.desk().renewals == 1
        })
        .await;
        interrupt.send_replace(Some(InterruptCause::OperatorStop));
    };
    let turn = async { tokio::join!(ctx.execute(agent.clone(), interrupts), stop).0 };
    let sent = world.sent_by(turn).await;
    assert_eq!(tokens(&sent), ["at-1"]);
    let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? \
               AND message_json LIKE '%Turn stopped by operator%'";
    let stops: i64 = scalar(&world.state.pool, sql, &[&agent.id]).await;
    assert_eq!(stops, 1);
    assert_eq!(world.stored_refresh_token().await, "rt-1");
    wait_until("the new refresh token", WAIT_DEADLINE, || async {
        world.stored_refresh_token().await == "rt-2"
    })
    .await;
}

/// Nor does it blame the sign-in, even one that has expired.
#[tokio::test]
async fn a_key_refused_elsewhere_renews_nothing() {
    let world = World::new().await;
    let sql = "UPDATE codex_auth SET refresh_failed = 1";
    exec(&world.state.pool, sql, &[]).await;
    for model in [BARE_GPT, GATED] {
        let agent = world.agent().await;
        world.on_request(|_| Some(ResponseTemplate::new(401)));
        let ctx = world.executor(model);
        let (told, sent) = world.failed_turn(&agent, &ctx).await;
        let refused = "Provider returned HTTP 401 (sign in again or update this provider's key)";
        assert_eq!((told.as_str(), sent.len()), (refused, 1), "{model}");
    }
    assert_eq!(world.desk().renewals, 0);
}

/// Every other failure of a summary keeps its three retries, and a judge has
/// none of its own.
#[tokio::test(flavor = "multi_thread")]
async fn other_refusals_are_retried_as_before() {
    let world = World::new().await;
    let cases = [(GPT, 503), (BARE_GPT, 401), (GATED, 401)];
    for (model, status) in cases {
        let agent = world.agent().await;
        world.fill(&agent).await;
        let mut ctx = world.executor(model);
        ctx.context_config.compact_tail_tokens = 100;
        for _ in 0..4 {
            world.on_request(move |_| Some(ResponseTemplate::new(status)));
        }
        let sent = world
            .sent_by(async { ctx.compact(&agent.id, 5_000, None).await.unwrap_err() })
            .await;
        assert_eq!(sent.len(), 4, "{model}");
        assert!(sent.iter().all(|it| it.body == sent[0].body), "{model}");

        world.on_request(move |_| Some(ResponseTemplate::new(status)));
        let (verdict, sent) = world.ask_judge(model).await;
        let failed = matches!(&verdict, Err(CallError::Unavailable(_)));
        assert!(failed && sent.len() == 1, "{model}: {verdict:?}");
    }
    assert_eq!(world.desk().renewals, 0);
}

/// Its message stays queued, so an agent left idle would be started forever.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_sign_in_halts_the_agent_until_the_user_acts() {
    for compacts in [false, true] {
        let world = World::new().await;
        let pool = &world.state.pool;
        let id = pinned_agent(pool, "pinned", GPT).await;
        let agent = agent_row(pool, &id).await;
        let mut config = (*world.state.config).clone();
        config.dispatcher.poll_interval_ms = 10;
        config.uploads.dir = world.dir.path().display().to_string();
        if compacts {
            world.fill(&agent).await;
            config.context = window(200_000, 1_000, 100);
        }
        world.expire();
        world.desk().refresh = "revoked".into();
        let deps = dispatcher_deps(&world.state, &world.executor(GPT), config);
        let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
        create_test_message(pool, &id, "go").await;
        let halted = || async { agent_row(pool, &id).await.status == AgentStatus::Errored };
        wait_until("the halt", WAIT_DEADLINE, halted).await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let row = agent_row(pool, &id).await;
        assert_eq!(row.status, AgentStatus::Errored);
        let told = row.error_message.unwrap();
        assert_eq!(told, format!("LLM error: {SIGNED_OUT}"));
        let asked = {
            let desk = world.desk();
            (desk.sent.len(), desk.renewals)
        };
        assert_eq!(asked, (1, 1));
        let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
        assert_eq!(scalar::<i64>(pool, sql, &[&id]).await, 1);
        dispatcher.abort();
    }
}
