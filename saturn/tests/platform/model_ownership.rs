//! Which account pays: the host and credential of every request while a Codex
//! sign-in or a custom provider comes and goes around an OpenAI API key.

use axum::http::StatusCode;
use saturn::api::auth_codex::{self, CodexLoginState};
use saturn::api::AppState;
use saturn::codex_oauth::Endpoints;
use saturn::config::{Config, ModelConfig};
use saturn::db::{AgentStatus, DEFAULT_CANVAS_ID};
use saturn::events::SystemEvent;
use saturn::executor::ExecutorContext;
use saturn::interrupt::{register_turn_model, InterruptCause};
use saturn::model_discovery::DiscoveredModel;
use saturn::provider_keys::ProviderName;
use saturn::user_store_sync::UserStoreSync;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{
    agent_row, create_test_agent, create_test_message, drain, exec, openai_chat_sse,
    openai_tool_call, scalar, sse_events, test_app_on_user_store, test_config, test_executor,
    wait_until, Api, WAIT_DEADLINE,
};
use crate::support::{dispatcher_deps, proxied_client};

#[allow(clippy::duplicate_mod)]
#[path = "../support/codex.rs"]
mod codex;
use codex::{agent_model, pinned_agent, provider, user_model, GATEWAY_URL};

/// Host and bearer token of the OpenAI API key and of the user's own gateway.
const KEY: (&str, &str) = ("api.openai.com", "sk-key");
const HOUSE: (&str, &str) = ("1.1.1.1", "sk-house");
const CODEX55: &str = "openai_resp::gpt-5.5";
/// Where tiers go when only the OpenAI key serves them.
const GPT: [&str; 3] = ["gpt-6-luna", "gpt-6.2-sol", "gpt-6.3-astra"];
const APPROVAL: &str = "/api/v1/settings/tool-approval";
/// Only the approval judge's instructions say this.
const JUDGE: &str = "Judge a call by concrete risk";
/// Outlives every test: only an interrupt ends a turn waiting for this reply.
const HELD: Duration = Duration::from_secs(300);

fn codex(token: &str) -> (&str, &str) {
    ("chatgpt.com", token)
}

/// What the issuer hands out next: one account, its token and its models.
#[derive(Clone, Default)]
struct Account {
    token: &'static str,
    slugs: Vec<&'static str>,
}

struct Issuer(Arc<Mutex<Account>>);

impl Respond for Issuer {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let Account { token, slugs } = self.0.lock().unwrap().clone();
        let slugs: Vec<Value> = slugs.iter().map(|s| json!({ "slug": s })).collect();
        ResponseTemplate::new(200).set_body_json(match request.method.as_str() {
            "GET" => json!({ "models": slugs }),
            _ => json!({"access_token": token, "refresh_token": "rt", "expires_in": 3600}),
        })
    }
}

type Replies = Arc<Mutex<VecDeque<ResponseTemplate>>>;

/// Answers with the queued replies, then always with the text `done`.
struct Model(Replies);

impl Respond for Model {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(reply) = self.0.lock().unwrap().pop_front() {
            return reply;
        }
        sse(match request.url.path().ends_with("/responses") {
            true => sse_events(&[
                json!({"type": "response.output_text.delta", "delta": "done"}),
                json!({"type": "response.completed", "response":
                    {"id": "r", "status": "completed", "model": "m", "output": []}}),
            ]),
            false => openai_chat_sse("done", &[]),
        })
    }
}

fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

/// A Responses reply that calls a harmless tool.
fn tool_round() -> ResponseTemplate {
    let call = json!({"type": "function_call", "id": "fc", "call_id": "call",
        "name": "search_agents", "arguments": "{}", "status": "completed"});
    sse(sse_events(&[
        json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
        json!({"type": "response.completed", "response":
            {"id": "r", "status": "completed", "model": "m", "output": [call]}}),
    ]))
}

/// Canvases of one user. Every model request reaches `models`, an HTTP proxy,
/// with the host and the credential it was meant for.
struct World {
    dir: tempfile::TempDir,
    config: Config,
    account: Arc<Mutex<Account>>,
    issuer: MockServer,
    replies: Replies,
    models: MockServer,
}

/// One booted runtime; dropping it stops its dispatcher.
struct Canvas {
    api: Api,
    state: AppState,
    dispatcher: tokio::task::JoinHandle<()>,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.dispatcher.abort();
    }
}

impl World {
    async fn new() -> Self {
        let account = Arc::new(Mutex::new(Account::default()));
        let issuer = MockServer::start().await;
        for verb in ["GET", "POST"] {
            let answer = Mock::given(method(verb)).respond_with(Issuer(account.clone()));
            answer.mount(&issuer).await;
        }
        let replies = Replies::default();
        let models = MockServer::start().await;
        let answer = Mock::given(method("POST")).respond_with(Model(replies.clone()));
        answer.mount(&models).await;
        let mut config = test_config();
        config.skills.enabled = false;
        config.skills.scout.enabled = false;
        config.tools.scout_interval_turns = 0;
        config.selfhost.codex_oauth = true;
        config.dispatcher.poll_interval_ms = 10;
        Self {
            dir: tempfile::tempdir().unwrap(),
            config,
            account,
            issuer,
            replies,
            models,
        }
    }

    /// A canvas with the OpenAI key saved and every tier on the user's gateway.
    async fn home(&self) -> Canvas {
        let home = self.boot(DEFAULT_CANVAS_ID).await;
        home.save_openai_key().await;
        let pool = &home.state.pool;
        let house = provider(pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
        user_model(pool, &house, "house", "House").await;
        home.house_tiers().await;
        home
    }

    /// From now on an OpenAI key lists [`GPT`], in no particular order.
    async fn list_openai_models(&mut self) -> MockServer {
        let listing = MockServer::start().await;
        let models = [GPT[2], GPT[0], GPT[1]].map(|id| json!({ "id": id }));
        let listed = ResponseTemplate::new(200).set_body_json(json!({ "data": models }));
        let answer = Mock::given(method("GET")).respond_with(listed);
        answer.mount(&listing).await;
        self.config.discovery.openai_models_url = listing.uri();
        listing
    }

    /// Starts the runtime of canvas `id` on its stored state.
    async fn boot(&self, id: &str) -> Canvas {
        let store = self.dir.path().join("users.db");
        let (_, mut state) =
            test_app_on_user_store(self.config.clone(), self.dir.path(), &store, id).await;
        state.codex_login = CodexLoginState::with_endpoints(Endpoints {
            base_url: format!("{}/backend/", self.issuer.uri()),
            issuer: self.issuer.uri(),
        });
        state.user_store = UserStoreSync::for_state(&state).await.unwrap();
        let api = Api::login(&saturn::api::router(state.clone()), "owner").await;
        saturn::api::heal_broken_tiers(&state).await;
        let ctx = self.executor(&state, "groq::unused");
        let mut deps = dispatcher_deps(&state, &ctx, (*state.config).clone());
        deps.resolved_tiers = state.tiers.clone();
        Canvas {
            api,
            state,
            dispatcher: tokio::spawn(saturn::dispatcher::run_dispatcher(deps)),
        }
    }

    fn executor(&self, state: &AppState, model: &str) -> ExecutorContext {
        ExecutorContext {
            client: proxied_client(state, &self.models.uri()),
            ..test_executor(state, model, "http://unused.invalid/")
        }
    }

    fn serve(&self, token: &'static str, slugs: &[&'static str]) {
        *self.account.lock().unwrap() = Account {
            token,
            slugs: slugs.to_vec(),
        };
    }

    fn queue(&self, replies: impl IntoIterator<Item = ResponseTemplate>) {
        self.replies.lock().unwrap().extend(replies);
    }

    /// Who was asked, and as whom, for each request `agent` has made.
    async fn paid(&self, agent: &str) -> Vec<(String, String)> {
        let marker = marker(agent);
        self.paid_where(|body| body.contains(&marker)).await
    }

    async fn paid_where(&self, wanted: impl Fn(&str) -> bool) -> Vec<(String, String)> {
        let sent = self.models.received_requests().await.unwrap();
        sent.iter()
            .filter(|r| wanted(&String::from_utf8_lossy(&r.body)))
            .map(|r| {
                let auth = r.headers["authorization"].to_str().unwrap();
                let token = auth.trim_start_matches("Bearer ").to_string();
                (r.url.host_str().unwrap().to_string(), token)
            })
            .collect()
    }

    /// A chat reply that spawns a cheap child and writes a file to be judged.
    fn errand_and_write(&self) -> ResponseTemplate {
        let child = json!({"title": "child", "message": "an errand", "model_tier": "cheap"});
        let file = json!({"path": self.dir.path().join("f"), "content": "x"});
        let calls = [
            openai_tool_call(0, "c0", "spawn_agent", child),
            openai_tool_call(1, "c1", "write_file", file),
        ];
        sse(openai_chat_sse("", &calls))
    }

    /// Runs one turn of `agent` and expects exactly one request, to `account`.
    async fn turn(&self, canvas: &Canvas, agent: &str, account: (&str, &str)) {
        self.turns(canvas, &[(agent, account)]).await;
    }

    async fn turns(&self, canvas: &Canvas, turns: &[(&str, (&str, &str))]) {
        let mut before = Vec::new();
        for (agent, _) in turns {
            before.push(self.paid(agent).await.len());
            canvas.say(agent).await;
        }
        for ((agent, account), before) in turns.iter().zip(before) {
            canvas.settled(agent).await;
            let row = agent_row(&canvas.state.pool, agent).await;
            assert_eq!(row.error_message, None, "{:?}", row.model);
            assert_paid(&self.paid(agent).await[before..], &[*account]);
        }
    }

    /// Starts a turn of `agent` whose next replies are `replies`, and returns
    /// once its first request is out.
    async fn start(&self, canvas: &Canvas, agent: &str, replies: Vec<ResponseTemplate>) {
        self.queue(replies);
        canvas.say(agent).await;
        wait_until("the first request", WAIT_DEADLINE, || async {
            !self.paid(agent).await.is_empty()
        })
        .await;
    }
}

/// Text only the conversation of `agent` holds.
fn marker(agent: &str) -> String {
    format!("message for {agent}")
}

#[track_caller]
fn assert_paid(paid: &[(String, String)], accounts: &[(&str, &str)]) {
    let paid: Vec<(&str, &str)> = paid.iter().map(|(h, t)| (h.as_str(), t.as_str())).collect();
    assert_eq!(paid, accounts);
}

impl Canvas {
    async fn house_tiers(&self) {
        let house = "openai::house";
        self.tiers(json!({"cheap": house, "normal": house, "powerful": house}))
            .await;
    }

    /// Waits until `[cheap, normal, powerful]` are `models`.
    async fn tiers_become(&self, models: [&str; 3]) {
        wait_until("the tiers heal", WAIT_DEADLINE, || async {
            let tiers = self.state.tiers.read().unwrap();
            [&tiers.cheap, &tiers.normal, &tiers.powerful] == models
        })
        .await;
    }

    async fn save_openai_key(&self) {
        let key = json!({"provider": "openai", "value": KEY.1});
        let saved = self.api.post("/api/v1/provider-keys", key).await;
        saved.is(StatusCode::NO_CONTENT);
    }

    async fn tiers(&self, tiers: Value) {
        let saved = self.api.post("/api/v1/settings/tier-models", tiers).await;
        saved.is(StatusCode::NO_CONTENT);
    }

    async fn judged_by(&self, model: &str) {
        let auto = json!({"mode": "auto", "second_layer": {"enabled": true, "model": model}});
        self.api.put(APPROVAL, auto).await.ok();
    }

    async fn child(&self) -> String {
        let sql = "SELECT id FROM agents WHERE title = 'child'";
        scalar(&self.state.pool, sql, &[]).await
    }

    /// From here on only the test itself starts turns.
    async fn stop_dispatching(&mut self) {
        self.dispatcher.abort();
        let _ = (&mut self.dispatcher).await;
    }

    /// What discovery with the API key finds.
    fn key_lists(&self, id: &str) {
        let mut discovered = self.state.discovered_models.write().unwrap();
        discovered.push(DiscoveredModel {
            id: id.into(),
            provider: ProviderName::OpenAI,
            display_name: id.into(),
            max_input_tokens: None,
            max_output_tokens: None,
            supports_thinking: None,
        });
    }

    /// Completes a sign-in as whoever the issuer serves, by pasted redirect.
    async fn sign_in(&self) {
        let (state, _) = self.state.codex_login.begin_login_for_test();
        let url = format!("http://localhost:1455/auth/callback?code=c&state={state}");
        let body = json!({ "redirect_url": url });
        self.api
            .post("/api/v1/auth/codex/complete", body)
            .await
            .ok();
    }

    async fn sign_out(&self) {
        let done = self.api.post("/api/v1/auth/codex/logout", json!({})).await;
        done.is(StatusCode::NO_CONTENT);
    }

    /// The background renewal, due now.
    async fn refresh(&self) {
        let sql = "UPDATE codex_auth SET expires_at = 0 WHERE id = 1";
        exec(&self.state.pool, sql, &[]).await;
        assert!(auth_codex::refresh_if_due(&self.state).await.unwrap());
    }

    async fn agent(&self, model: Option<&str>) -> String {
        let title = uuid::Uuid::new_v4().to_string();
        let body = json!({ "title": title, "model": model });
        let created = self.api.post("/api/v1/agents", body).await;
        let id = created.is(StatusCode::CREATED)["id"].clone();
        id.as_str().unwrap().into()
    }

    async fn say(&self, agent: &str) {
        create_test_message(&self.state.pool, agent, &marker(agent)).await;
    }

    async fn model(&self, agent: &str) -> Option<String> {
        agent_model(&self.state.pool, agent).await
    }

    /// Waits until `agent` has nothing left to do, or halted.
    async fn settled(&self, agent: &str) {
        let pool = &self.state.pool;
        let waiting = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
        wait_until("the turn ends", Duration::from_secs(60), || async {
            let status = agent_row(pool, agent).await.status;
            status == AgentStatus::Errored
                || status == AgentStatus::Idle && scalar::<i64>(pool, waiting, &[agent]).await == 0
        })
        .await;
    }

    /// The turn ended by a stop, not by an answer or an error.
    async fn assert_stopped(&self, agent: &str) {
        self.settled(agent).await;
        let sql = "SELECT COUNT(*) FROM agent_history WHERE agent_id = ? \
                   AND message_json LIKE '%Turn stopped by operator%'";
        assert_eq!(scalar::<i64>(&self.state.pool, sql, &[agent]).await, 1);
        let row = agent_row(&self.state.pool, agent).await;
        assert_eq!((row.status, row.error_message), (AgentStatus::Idle, None));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_pin_keeps_its_account_from_sign_in_to_restart() {
    let world = World::new().await;
    let mut home = world.home().await;
    let mut on_key = Vec::new();
    // Without a sign-in the key also serves the `openai_resp::` names.
    for model in ["gpt-5.5", "openai::gpt-4o", CODEX55, "openai_resp::gpt-4o"] {
        on_key.push(pinned_agent(&home.state.pool, model, model).await);
    }
    let on_key: Vec<_> = on_key.iter().map(|agent| (agent.as_str(), KEY)).collect();
    world.turns(&home, &on_key).await;

    world.serve("at-1", &["gpt-5.5", "gpt-4o"]);
    home.sign_in().await;
    let own_names = ["gpt-5.5", "openai::gpt-4o"].repeat(2);
    for ((agent, _), name) in on_key.iter().zip(own_names) {
        assert_eq!(home.model(agent).await.as_deref(), Some(name));
    }
    let on_codex = home.agent(Some(CODEX55)).await;
    let all = async |home: &Canvas, account| {
        let turns = [&on_key[..], &[(on_codex.as_str(), account)]].concat();
        world.turns(home, &turns).await;
    };
    all(&home, codex("at-1")).await;

    world.serve("at-2", &["gpt-5.5", "gpt-4o"]);
    home.refresh().await;
    all(&home, codex("at-2")).await;

    drop(home);
    home = world.boot(DEFAULT_CANVAS_ID).await;
    all(&home, codex("at-2")).await;

    home.sign_out().await;
    assert_eq!(home.model(&on_codex).await, None);
    all(&home, HOUSE).await;

    world.serve("at-3", &["gpt-5.5"]);
    home.sign_in().await;
    all(&home, HOUSE).await;
}

/// Only the key is saved: nobody picks a model and nothing restarts.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_openai_key_serves_agents_without_a_model() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let agent = home.agent(None).await;

    home.save_openai_key().await;
    home.tiers_become(GPT).await;
    world.turn(&home, &agent, KEY).await;
    let sent = world.paid_where(|body| body.contains(r#""model":"gpt-6.2-sol""#));
    assert_paid(&sent.await, &[KEY]);
}

/// The other canvas reads the change from the store they share.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_change_on_one_canvas_heals_the_tiers_of_a_running_one() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let running = world.boot("c-running").await;
    let agent = running.agent(None).await;

    home.save_openai_key().await;
    running.tiers_become(GPT).await;
    world.turn(&running, &agent, KEY).await;

    let pool = &home.state.pool;
    let house = provider(pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
    user_model(pool, &house, "house", "House").await;
    let removed = home.api.delete("/api/v1/provider-keys/openai").await;
    removed.is(StatusCode::NO_CONTENT);
    running.tiers_become(["openai::house"; 3]).await;
    world.turn(&running, &agent, HOUSE).await;
}

/// The next request finds the keys unchanged, so nothing else would heal.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_request_does_not_cut_off_the_heal_after_a_key_change() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let mut running = world.boot("c-running").await;
    running.stop_dispatching().await;
    let store = running.state.user_store.clone();
    store.refresh().await;
    home.save_openai_key().await;

    let heal = running.state.last_heal.lock().await;
    let mut reload = Box::pin(store.refresh());
    let early = tokio::time::timeout(Duration::from_millis(200), &mut reload).await;
    assert!(early.is_err(), "a changed key heals the tiers");
    drop(reload);
    drop(heal);
    store.refresh().await;
    running.tiers_become(GPT).await;
}

/// The login still has a token, but only a new sign-in can renew it.
#[tokio::test(flavor = "multi_thread")]
async fn tiers_never_heal_onto_an_expired_sign_in() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    home.save_openai_key().await;
    home.tiers_become(GPT).await;
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    let pool = &home.state.pool;
    for expired in [true, false] {
        let house = provider(pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
        user_model(pool, &house, "house", "House").await;
        // The sign-in also backs a tier, which would make it the first choice.
        home.house_tiers().await;
        home.tiers(json!({ "powerful": CODEX55 })).await;
        let sql = "UPDATE codex_auth SET refresh_failed = ? WHERE id = 1";
        exec(pool, sql, &[if expired { "1" } else { "0" }]).await;
        let uri = format!("/api/v1/custom-providers/{house}");
        home.api.delete(&uri).await.is(StatusCode::NO_CONTENT);
        let healed = if expired {
            [GPT[0], GPT[1], CODEX55]
        } else {
            [CODEX55; 3]
        };
        home.tiers_become(healed).await;
    }
}

/// Until the new owners are published, the key would pay for their models.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_heals_and_lists_only_once_the_owners_are_published() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let mut running = world.boot("c-running").await;
    running.stop_dispatching().await;
    let store = running.state.user_store.clone();
    store.refresh().await;
    let normal = || running.state.tiers.read().unwrap().normal.clone();
    let before = normal();

    let outage = "CREATE TRIGGER outage BEFORE INSERT ON settings \
                  WHEN NEW.key = 'provider_model_names' BEGIN SELECT RAISE(ABORT, 'outage'); END";
    exec(&running.state.pool, outage, &[]).await;
    home.save_openai_key().await;
    let pool = &home.state.pool;
    let house = provider(pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
    user_model(pool, &house, "house", "House").await;
    for _ in 0..2 {
        store.refresh().await;
        assert_eq!(normal(), before);
    }

    exec(&running.state.pool, "DROP TRIGGER outage", &[]).await;
    store.refresh().await;
    running.tiers_become(["openai::house"; 3]).await;
    wait_until("the listing lands", WAIT_DEADLINE, || async {
        !running.state.discovered_models.read().unwrap().is_empty()
    })
    .await;
}

/// Provider name and `from_sign_in` of every tier change in `events`.
fn tier_moves(events: Vec<SystemEvent>) -> Vec<(Option<String>, bool)> {
    let moves = events.into_iter().filter_map(|event| match event {
        SystemEvent::SettingsTierModelsUpdated {
            provider_name,
            from_sign_in,
            ..
        } => Some((provider_name, from_sign_in)),
        _ => None,
    });
    moves.collect()
}

/// A local model spends no key, so nobody is told that one is billed.
#[tokio::test(flavor = "multi_thread")]
async fn leaving_the_sign_in_is_named_only_when_a_credential_pays_instead() {
    for (operator, expected) in [
        (Some(("ollama", None)), (None, false)),
        (Some(("openai", Some("OPERATOR_KEY"))), (None, true)),
        (None, (Some("House".to_string()), true)),
    ] {
        let mut world = World::new().await;
        if let Some((adapter, key)) = operator {
            let model = ModelConfig {
                adapter: adapter.into(),
                model_name: "operators".into(),
                endpoint: None,
                api_key_env: key.map(str::to_string),
                byok_provider: None,
            };
            world.config.models.insert("my-own".into(), model);
            let tiers = &mut world.config.tiers;
            for tier in [&mut tiers.cheap, &mut tiers.normal, &mut tiers.powerful] {
                *tier = "my-own".into();
            }
        }
        let home = world.boot(DEFAULT_CANVAS_ID).await;
        if operator.is_none() {
            let pool = &home.state.pool;
            let house = provider(pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
            user_model(pool, &house, "house", "House").await;
        }
        world.serve("at-1", &["gpt-5.5"]);
        home.sign_in().await;
        home.tiers(json!({"cheap": CODEX55, "normal": CODEX55, "powerful": CODEX55}))
            .await;
        let mut events = home.state.events.subscribe();
        home.sign_out().await;
        let moves = tier_moves(drain(&mut events));
        assert_eq!(moves, vec![expected; 3], "{operator:?}");
    }
}

/// The notice tells whoever pays for it when a tier starts to spend a key.
#[tokio::test(flavor = "multi_thread")]
async fn a_healed_tier_names_its_provider_and_the_sign_in_it_left() {
    let mut world = World::new().await;
    let _listing = world.list_openai_models().await;
    let mut home = world.boot(DEFAULT_CANVAS_ID).await;
    home.stop_dispatching().await;
    let mut events = home.state.events.subscribe();
    let mut moved_to = |provider: &str, from_sign_in: bool| {
        let moves = tier_moves(drain(&mut events));
        assert_eq!(moves, vec![(Some(provider.into()), from_sign_in); 3]);
    };

    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    moved_to("Codex", false);
    world.serve("at-2", &["gpt-5.4"]);
    home.refresh().await;
    moved_to("Codex", false);
    home.save_openai_key().await;
    // Answers after its heal: one that overlaps the sign-out adds moves.
    let discover = "/api/v1/provider-keys/openai/discover";
    home.api.post(discover, json!({})).await.ok();
    home.sign_out().await;
    moved_to("OpenAI", true);
    let house = provider(
        &home.state.pool,
        "House",
        GATEWAY_URL,
        "openai",
        Some(HOUSE.1),
    )
    .await;
    user_model(&home.state.pool, &house, "house", "House").await;
    let removed = home.api.delete("/api/v1/provider-keys/openai").await;
    removed.is(StatusCode::NO_CONTENT);
    home.tiers_become(["openai::house"; 3]).await;
    moved_to("House", false);
}

/// Without an API key there is nothing to fall back to, and after a sign-out
/// even a pin written behind Saturn's back must not find one.
#[tokio::test(flavor = "multi_thread")]
async fn a_signed_out_name_is_refused_even_after_a_restart() {
    let world = World::new().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    let agent = home.agent(Some(CODEX55)).await;
    world.turn(&home, &agent, codex("at-1")).await;
    home.sign_out().await;
    home.save_openai_key().await;

    let body = json!({"title": "late", "model": CODEX55});
    let refused = home.api.post("/api/v1/agents", body).await;
    refused.code(StatusCode::BAD_REQUEST, "unknown_model");
    drop(home);
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let stale = pinned_agent(&home.state.pool, "stale", CODEX55).await;
    home.say(&stale).await;
    home.settled(&stale).await;
    let error = agent_row(&home.state.pool, &stale).await.error_message;
    let error = error.expect("a refused model halts its agent");
    assert!(error.contains("This provider was removed"), "{error}");
    assert_paid(&world.paid(&stale).await, &[]);
}

/// A sign-out clears stored tiers, but cannot edit the operator's config.
#[tokio::test(flavor = "multi_thread")]
async fn an_operators_codex_tier_heals_after_a_sign_out() {
    let mut world = World::new().await;
    world.config.tiers.normal = CODEX55.into();
    let mut home = world.boot(DEFAULT_CANVAS_ID).await;
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    let agent = home.agent(None).await;
    world.turn(&home, &agent, codex("at-1")).await;
    let pool = home.state.pool.clone();
    let house = provider(&pool, "House", GATEWAY_URL, "openai", Some(HOUSE.1)).await;
    user_model(&pool, &house, "house", "House").await;

    home.sign_out().await;
    world.turn(&home, &agent, HOUSE).await;
    // A stored tier may also name it, such as one from an old backup.
    drop(home);
    codex::set_setting(&pool, "tier_normal", CODEX55).await;
    home = world.boot(DEFAULT_CANVAS_ID).await;
    world.turn(&home, &agent, HOUSE).await;
    world.serve("at-2", &["gpt-5.5"]);
    home.sign_in().await;
    world.turn(&home, &agent, HOUSE).await;
}

/// The API-key turn was sent under the name Codex now owns.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_keeps_a_running_api_key_turn_on_its_key() {
    for tier_routed in [false, true] {
        let world = World::new().await;
        let home = world.home().await;
        let pool = &home.state.pool;
        pinned_agent(pool, "already on the key's own name", "gpt-5.5").await;
        let agent = match tier_routed {
            false => pinned_agent(pool, "legacy", CODEX55).await,
            true => {
                home.key_lists("gpt-5.5");
                home.tiers(json!({ "normal": CODEX55 })).await;
                create_test_agent(pool, "tiered", None).await.id
            }
        };
        let mut events = home.state.events.subscribe();
        world
            .start(&home, &agent, vec![tool_round().set_delay(HELD)])
            .await;
        world.serve("at-1", &["gpt-5.5"]);
        home.sign_in().await;
        home.settled(&agent).await;

        let paid = world.paid(&agent).await;
        assert_paid(&paid, &[KEY, KEY]);
        let row = agent_row(pool, &agent).await;
        assert_eq!(row.error_message, None);
        let events = drain(&mut events);
        let updated = events.iter().filter_map(|e| match e {
            SystemEvent::AgentUpdated { id, .. } => Some(id),
            _ => None,
        });
        let updated: Vec<_> = updated.collect();
        if tier_routed {
            assert!(updated.is_empty(), "{updated:?}");
            assert_eq!(home.state.tiers.read().unwrap().normal, "gpt-5.5");
            assert!(events.iter().any(|e| matches!(e,
                SystemEvent::SettingsTierModelsUpdated { tier, model: Some(model), .. }
                    if tier == "normal" && model == "gpt-5.5")));
        } else {
            assert_eq!(updated, [&agent]);
            assert_eq!(row.model.as_deref(), Some("gpt-5.5"));
        }
    }
}

/// The turn itself runs elsewhere; its children and judges use the tiers it
/// was dispatched with.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_keeps_a_running_turns_children_and_judges_on_the_key() {
    let world = World::new().await;
    let home = world.home().await;
    home.key_lists("gpt-5.5");
    home.tiers(json!({ "cheap": CODEX55 })).await;
    home.judged_by("cheap").await;
    let parent = home.agent(Some("openai::house")).await;
    let held = ResponseTemplate::new(200).set_delay(HELD);
    world.start(&home, &parent, vec![held]).await;

    world.queue([world.errand_and_write()]);
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    home.settled(&parent).await;
    let child = home.child().await;
    home.settled(&child).await;

    assert_eq!(home.model(&child).await.as_deref(), Some("gpt-5.5"));
    let parents = marker(&parent);
    let childs = world.paid_where(|body| body.contains("an errand") && !body.contains(&parents));
    assert_paid(&childs.await, &[KEY]);
    let mut paid = world.paid(&parent).await;
    paid.retain(|(host, _)| host != HOUSE.0);
    assert!(!paid.is_empty(), "the write was judged");
    assert_paid(&paid, &vec![KEY; paid.len()]);
}

/// `openai::gpt-4o` is the gateway's model until it goes, then the API key's.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_gateway_never_leaves_children_or_judges_to_the_key() {
    const GPT4O: &str = "openai::gpt-4o";
    for (cheap, judge, judge_after) in [
        (GPT4O, "cheap", "cheap"),
        ("openai::house", GPT4O, "removed::openai::gpt-4o"),
    ] {
        let world = World::new().await;
        let home = world.home().await;
        let pool = &home.state.pool;
        let vendor = provider(pool, "Vendor", GATEWAY_URL, "openai", Some("sk-vendor")).await;
        user_model(pool, &vendor, "gpt-4o", "GPT").await;
        home.key_lists(GPT4O);
        home.tiers(json!({ "cheap": cheap })).await;
        home.judged_by(judge).await;
        let parent = home.agent(Some("openai::house")).await;
        let held = ResponseTemplate::new(200).set_delay(HELD);
        world.start(&home, &parent, vec![held]).await;

        world.queue([world.errand_and_write()]);
        let vendor = format!("/api/v1/custom-providers/{vendor}");
        home.api.delete(&vendor).await.is(StatusCode::NO_CONTENT);
        home.settled(&parent).await;
        let child = home.child().await;
        home.settled(&child).await;

        assert_ne!(home.model(&child).await.as_deref(), Some(GPT4O));
        let paid = world.paid_where(|_| true).await;
        assert_paid(&paid, &vec![HOUSE; paid.len()]);
        let settings = home.api.get(APPROVAL).await.ok();
        assert_eq!(settings["second_layer"]["model"], judge_after);
        let refused = settings.get("second_layer_unroutable").is_some();
        assert_eq!(refused, judge == GPT4O, "{settings}");
        let judged = world.paid_where(|body| body.contains(JUDGE)).await;
        assert_eq!(judged.is_empty(), refused);
    }
}

/// The turn was claimed with the old pin but has not said so yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_turn_restarts_before_its_first_request() {
    for (signed_in, moved_to) in [(false, Some("gpt-5.5")), (true, None)] {
        let world = World::new().await;
        let mut home = world.home().await;
        home.stop_dispatching().await;
        world.serve("at-1", &["gpt-5.5"]);
        if signed_in {
            home.sign_in().await;
        }
        let (pool, turns) = (&home.state.pool, &home.state.interrupt_map);
        let agent = pinned_agent(pool, "claimed", CODEX55).await;
        home.say(&agent).await;
        let row = agent_row(pool, &agent).await;
        let claimed = saturn::dispatcher::claim_dispatch_turn(pool, turns, &agent).await;
        let (claim, interrupts) = claimed.unwrap().expect("a message is waiting");
        match signed_in {
            true => home.sign_out().await,
            false => home.sign_in().await,
        }

        let turn = world.executor(&home.state, CODEX55);
        turn.execute_claimed(row, interrupts, claim).await.unwrap();
        assert_paid(&world.paid(&agent).await, &[]);
        assert_eq!(home.model(&agent).await.as_deref(), moved_to);
        let waiting = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
        assert_eq!(scalar::<i64>(pool, waiting, &[&agent]).await, 1);
    }
}

/// No scan may read pins half way through, and no turn may reach the new owner
/// of its model before it is interrupted.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_waits_for_scans_and_publishes_with_the_interrupts() {
    let world = World::new().await;
    let mut home = world.home().await;
    home.stop_dispatching().await;
    let state = &home.state;
    let agent = pinned_agent(&state.pool, "legacy", CODEX55).await;
    let (turn, interrupts) = watch::channel(None);
    let turns = state.interrupt_map.clone();
    turns.lock().unwrap().insert(agent.clone(), turn.into());
    register_turn_model(&turns, &agent, CODEX55);
    world.serve("at-1", &["gpt-5.5"]);

    let scan_gate = state.dispatcher_control.lock().unwrap().scan_gate.clone();
    let scan = scan_gate.lock().await;
    let observe = async {
        wait_until("the stored login", WAIT_DEADLINE, || async {
            codex::codex_auth(&state.pool).await.is_some()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(home.model(&agent).await.as_deref(), Some(CODEX55));

        let (held, is_held) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _turns = turns.lock().unwrap();
            held.send(()).unwrap();
            released.recv().unwrap();
        });
        is_held.await.unwrap();
        drop(scan);
        wait_until(
            "the map waits for the interrupts",
            WAIT_DEADLINE,
            || async {
                let live = state.models_overrides.try_read();
                matches!(live, Err(TryLockError::WouldBlock))
            },
        )
        .await;
        assert_eq!(*interrupts.borrow(), None);
        release.send(()).unwrap();
        holder.join().unwrap();
    };
    tokio::join!(home.sign_in(), observe);
    assert_eq!(*interrupts.borrow(), Some(InterruptCause::ModelChanged));
    let live = state.models_overrides.read().unwrap();
    assert_eq!(live[CODEX55].resolved_key.as_deref(), Some("at-1"));
}

/// A sign-in and a gateway both take the name for themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_taken_on_one_canvas_frees_the_key_pins_of_every_canvas() {
    for gateway in [false, true] {
        let world = World::new().await;
        let home = world.home().await;
        let running = world.boot("c-running").await;
        let stopped = world.boot("c-stopped").await;
        let mut agents = Vec::new();
        for canvas in [&home, &running, &stopped] {
            canvas.house_tiers().await;
            agents.push(pinned_agent(&canvas.state.pool, "legacy", CODEX55).await);
        }
        drop(stopped);
        for (canvas, agent) in [(&home, &agents[0]), (&running, &agents[1])] {
            world
                .start(canvas, agent, vec![tool_round().set_delay(HELD)])
                .await;
        }
        if gateway {
            let vendor = json!({"display_name": "Vendor", "base_url": GATEWAY_URL,
                "wire_protocol": "openai_resp", "api_key": "sk-vendor"});
            let vendor = home.api.post("/api/v1/custom-providers", vendor).await;
            let vendor = vendor.is(StatusCode::CREATED)["id"].clone();
            let uri = format!(
                "/api/v1/custom-providers/{}/models",
                vendor.as_str().unwrap()
            );
            let model = json!({"model_id": "gpt-5.5", "display_label": "GPT"});
            home.api.post(&uri, model).await.is(StatusCode::CREATED);
        } else {
            world.serve("at-1", &["gpt-5.5"]);
            home.sign_in().await;
        }

        for (canvas, agent) in [(&home, &agents[0]), (&running, &agents[1])] {
            // The interrupted turn, not the one before it, must have ended.
            wait_until("the restarted turn", WAIT_DEADLINE, || async {
                world.paid(agent).await.len() == 2
            })
            .await;
            canvas.settled(agent).await;
            assert_paid(&world.paid(agent).await, &[KEY, KEY]);
            assert_eq!(canvas.model(agent).await.as_deref(), Some("gpt-5.5"));
        }
        let stopped = world.boot("c-stopped").await;
        world.turn(&stopped, &agents[2], KEY).await;
        assert_eq!(stopped.model(&agents[2]).await.as_deref(), Some("gpt-5.5"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slug_dropped_mid_turn_stops_the_turn_on_its_own_account() {
    for retrying in [false, true] {
        let world = World::new().await;
        let home = world.home().await;
        world.serve("at-1", &["gpt-5.5", "gpt-5.4"]);
        home.sign_in().await;
        let dropped = home.agent(Some("openai_resp::gpt-5.4")).await;
        let kept = home.agent(Some(CODEX55)).await;
        if retrying {
            let failures = vec![ResponseTemplate::new(503); 100];
            world.start(&home, &dropped, failures).await;
            wait_until("a retry", WAIT_DEADLINE, || async {
                let row = agent_row(&home.state.pool, &dropped).await;
                row.status == AgentStatus::Reconnecting
            })
            .await;
        } else {
            let held = tool_round().set_delay(HELD);
            world.start(&home, &dropped, vec![held]).await;
        }
        world.serve("at-2", &["gpt-5.5"]);
        home.refresh().await;

        home.assert_stopped(&dropped).await;
        let paid = world.paid(&dropped).await;
        assert_paid(&paid, &vec![codex("at-1"); paid.len()]);
        assert_eq!(home.model(&dropped).await, None);
        world.replies.lock().unwrap().clear();
        world.turn(&home, &dropped, HOUSE).await;
        world.turn(&home, &kept, codex("at-2")).await;
    }
}

/// A token that Codex refuses is renewed in the turn, whose model may be gone
/// by then.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_token_is_renewed_and_the_key_never_steps_in() {
    for kept in [true, false] {
        let world = World::new().await;
        let home = world.home().await;
        world.serve("at-1", &["gpt-5.5"]);
        home.sign_in().await;
        let agent = home.agent(Some(CODEX55)).await;
        world.serve("at-2", &[if kept { "gpt-5.5" } else { "gpt-5.4" }]);
        let refused = vec![ResponseTemplate::new(401)];
        world.start(&home, &agent, refused).await;
        if kept {
            home.settled(&agent).await;
            let paid = [codex("at-1"), codex("at-2")];
            assert_paid(&world.paid(&agent).await, &paid);
        } else {
            home.assert_stopped(&agent).await;
            assert_paid(&world.paid(&agent).await, &[codex("at-1")]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_out_covers_every_canvas_running_or_not() {
    let world = World::new().await;
    let home = world.home().await;
    let running = world.boot("c-running").await;
    let stopped = world.boot("c-stopped").await;
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    let mut agents = Vec::new();
    for canvas in [&home, &running, &stopped] {
        canvas.house_tiers().await;
        canvas.tiers(json!({ "powerful": CODEX55 })).await;
        agents.push(canvas.agent(Some(CODEX55)).await);
    }
    drop(stopped);
    let mut events = running.state.events.subscribe();
    for (canvas, agent) in [(&home, &agents[0]), (&running, &agents[1])] {
        world
            .start(canvas, agent, vec![tool_round().set_delay(HELD)])
            .await;
    }

    home.sign_out().await;
    for (canvas, agent) in [(&home, &agents[0]), (&running, &agents[1])] {
        canvas.assert_stopped(agent).await;
        assert_paid(&world.paid(agent).await, &[codex("at-1")]);
    }
    let events = drain(&mut events);
    assert!(events
        .iter()
        .any(|e| matches!(e, SystemEvent::ModelsUpdated { .. })));
    // Signed in again before the third canvas wakes: its pin is no less stale.
    world.serve("at-2", &["gpt-5.5"]);
    home.sign_in().await;
    let stopped = world.boot("c-stopped").await;
    for (canvas, agent) in [&home, &running, &stopped].into_iter().zip(&agents) {
        assert_eq!(canvas.model(agent).await, None);
        assert_ne!(canvas.state.tiers.read().unwrap().powerful, CODEX55);
        world.turn(canvas, agent, HOUSE).await;
    }
}

/// `openai::gpt-4o` is also the API key's own name for that model.
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_name_that_goes_away_stops_its_turns() {
    for (wire, id, removed) in [
        ("openai_resp", "vendor-1", "model"),
        ("openai_resp", "gpt-5.5", "provider"),
        ("openai_resp", "gpt-5.5", "wire protocol"),
        ("openai", "gpt-4o", "provider"),
        ("openai", "vendor-2", "model"),
    ] {
        let world = World::new().await;
        let home = world.home().await;
        let pool = &home.state.pool;
        let vendor = provider(pool, "Vendor", GATEWAY_URL, wire, Some("sk-vendor")).await;
        user_model(pool, &vendor, id, id).await;
        let name = format!("{wire}::{id}");
        let agent = home.agent(Some(&name)).await;
        let held = ResponseTemplate::new(200).set_delay(HELD);
        world.start(&home, &agent, vec![held]).await;

        let uri = format!("/api/v1/custom-providers/{vendor}");
        let done = match removed {
            "model" => {
                let model = "SELECT id FROM custom_models WHERE provider_id = ?";
                let model: String = scalar(pool, model, &[&vendor]).await;
                let uri = format!("/api/v1/custom-models/{model}");
                home.api.delete(&uri).await
            }
            "provider" => home.api.delete(&uri).await,
            _ => {
                let update = json!({"display_name": "Vendor", "base_url": GATEWAY_URL,
                    "wire_protocol": "openai"});
                home.api.put(&uri, update).await
            }
        };
        done.is(StatusCode::NO_CONTENT);
        home.assert_stopped(&agent).await;
        assert_paid(&world.paid(&agent).await, &[("1.1.1.1", "sk-vendor")]);
        world.turn(&home, &agent, HOUSE).await;

        let refused = home
            .state
            .models_overrides
            .read()
            .unwrap()
            .get(&name)
            .cloned();
        let own_name = name == "openai::gpt-4o";
        assert_eq!(refused.is_none(), own_name, "{name}");
    }
}

/// The tier's own provider still offers the model, only under another name.
#[tokio::test(flavor = "multi_thread")]
async fn a_tier_follows_its_provider_to_another_wire_protocol() {
    let world = World::new().await;
    let home = world.boot(DEFAULT_CANVAS_ID).await;
    let pool = &home.state.pool;
    let vendor = provider(pool, "Vendor", GATEWAY_URL, "openai", Some("sk-vendor")).await;
    user_model(pool, &vendor, "m", "M").await;
    let other = provider(pool, "Other", GATEWAY_URL, "openai", Some("sk-other")).await;
    user_model(pool, &other, "n", "N").await;
    home.tiers(json!({ "normal": "openai::m" })).await;
    let mut events = home.state.events.subscribe();

    let update = json!({"display_name": "Vendor", "base_url": GATEWAY_URL,
        "wire_protocol": "openai_resp"});
    let uri = format!("/api/v1/custom-providers/{vendor}");
    home.api.put(&uri, update).await.is(StatusCode::NO_CONTENT);
    let stored = codex::setting(pool, "tier_normal").await;
    assert_eq!(stored.as_deref(), Some("openai_resp::m"));
    let events = drain(&mut events);
    let moves = events.iter().filter_map(|e| match e {
        SystemEvent::SettingsTierModelsUpdated { tier, model, .. } if tier == "normal" => {
            model.as_deref()
        }
        _ => None,
    });
    assert_eq!(moves.collect::<Vec<_>>(), ["openai_resp::m"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn both_variants_are_listed_and_only_the_codex_one_says_so() {
    let world = World::new().await;
    let home = world.home().await;
    home.key_lists("gpt-5.5");
    world.serve("at-1", &["gpt-5.5"]);
    home.sign_in().await;
    let listed = home.api.get("/api/v1/models").await.ok();
    let rows: Vec<[&str; 3]> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| ["id", "group", "label"].map(|key| row[key].as_str().unwrap()))
        .filter(|[id, ..]| id.ends_with("gpt-5.5"))
        .collect();
    assert_eq!(
        rows,
        [
            ["gpt-5.5", "OpenAI", "gpt-5.5"],
            [CODEX55, "Codex", "gpt-5.5 (Codex)"]
        ]
    );
}

/// Saving a provider's key is how its owner says the refusal was fixed.
#[tokio::test(flavor = "multi_thread")]
async fn saving_a_providers_key_asks_for_reasoning_summaries_again() {
    let world = World::new().await;
    let home = world.home().await;
    let pool = &home.state.pool;
    let key = "sk-unverified-vendor";
    let vendor = provider(pool, "Vendor", GATEWAY_URL, "openai_resp", Some(key)).await;
    user_model(pool, &vendor, "gpt-5.2", "GPT").await;
    let asks = |r: &Request| {
        let body: Value = r.body_json().unwrap();
        body["reasoning"].get("summary").is_some()
    };
    let refusal = json!({"error": {"message": "unverified", "param": "reasoning.summary",
        "type": "invalid_request_error", "code": "unsupported_value"}});
    Mock::given(method("POST"))
        .and(asks)
        .respond_with(ResponseTemplate::new(400).set_body_json(refusal))
        .with_priority(1)
        .mount(&world.models)
        .await;
    let agent = home.agent(Some("openai_resp::gpt-5.2")).await;
    let requests = async || {
        let before = world.paid(&agent).await.len();
        home.say(&agent).await;
        home.settled(&agent).await;
        world.paid(&agent).await.len() - before
    };
    assert_eq!(requests().await, 2, "refused, then resent without it");
    assert_eq!(requests().await, 1, "remembered");

    let uri = format!("/api/v1/custom-providers/{vendor}");
    let mut update = json!({"display_name": "Vendor", "base_url": GATEWAY_URL,
        "wire_protocol": "openai_resp"});
    let saved = home.api.put(&uri, update.clone()).await;
    saved.is(StatusCode::NO_CONTENT);
    assert_eq!(requests().await, 1, "no key was saved");
    update["api_key"] = json!(key);
    home.api.put(&uri, update).await.is(StatusCode::NO_CONTENT);
    assert_eq!(requests().await, 2, "asked again");
}
