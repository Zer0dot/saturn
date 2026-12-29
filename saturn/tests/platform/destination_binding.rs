//! Who receives private reasoning: every request's host, credential and
//! carried reasoning while keys, accounts and endpoints change around a
//! conversation. All of them end at a loopback proxy.

use crate::common::{
    anthropic_sse, create_test_agent, create_test_message, run_turn, say, scalar, sse_events,
    test_app_on_user_store, test_config, test_credential_key, test_executor, Api, Tap,
    TEST_CREDENTIAL_KEY, WAIT_DEADLINE,
};
use crate::support::proxied_client_after;
use futures::StreamExt as _;
use genai::chat::ChatRole;
use saturn::api::AppState;
use saturn::config::ModelOverride;
use saturn::db::{self, Agent, DEFAULT_CANVAS_ID};
use saturn::executor::ExecutorContext;
use saturn::interrupt::InterruptCause;
use saturn::provider_keys::ProviderName::{self, Anthropic, DeepSeek, Gemini, OpenAI};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[allow(clippy::duplicate_mod)]
#[path = "../support/codex.rs"]
mod codex;
use codex::{provider, publish_custom_models, user_model, Login};

const GPT: &str = "openai_resp::gpt-5.6";
/// The same model on the API key, whoever owns the namespaced name.
const BARE_GPT: &str = "gpt-5.6";
const CLAUDE: &str = "claude-opus-4-8";
/// Its requests also carry Anthropic's prefix check.
const CHECKED_CLAUDE: &str = "claude-opus-5-6";
const FLASH: &str = "gemini-3.7-flash";
const R1: &str = "deepseek::deepseek-v4-pro";
const TURN_STATE: &str = "secret-turn-state";

type Work = Box<dyn FnOnce() + Send>;

/// Something to do once, at a moment only the test server or client sees.
#[derive(Clone, Default)]
struct Hook(Arc<Mutex<Option<Work>>>);

impl Hook {
    fn set(&self, work: impl FnOnce() + Send + 'static) {
        *self.0.lock().unwrap() = Some(Box::new(work));
    }

    /// Whether there was anything to do.
    fn run(&self) -> bool {
        let work = self.0.lock().unwrap().take();
        work.map(|work| work()).is_some()
    }
}

/// Host and credential a request was sent with.
fn payee(request: &Request) -> (String, String) {
    let header = |name: &str| Some(request.headers.get(name)?.to_str().unwrap());
    let key = header("authorization")
        .map(|value| value.trim_start_matches("Bearer "))
        .or_else(|| header("x-api-key"))
        .or_else(|| header("x-goog-api-key"));
    let host = request.url.host_str().unwrap();
    (host.to_string(), key.unwrap_or_default().to_string())
}

/// How an answer names its issuer. The key is reversed, so finding it as it
/// is in a log can only be a leak.
fn alias((host, key): (&str, &str)) -> String {
    let key: String = key.chars().rev().collect();
    format!("<{host} {key}>")
}

/// Every provider: an answer whose text, readable and opaque reasoning each
/// name who gave it. A pending outage runs instead, as one 503.
struct Provider(Hook);

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if self.0.run() {
            return ResponseTemplate::new(503).set_body_string("{}");
        }
        let (host, key) = payee(request);
        let [said, readable, opaque] =
            ["said", "readable", "opaque"].map(|kind| kind.to_string() + &alias((&host, &key)));
        let path = request.url.path();
        let body = if path.ends_with("/messages") {
            let thinking = json!({"type":"thinking", "thinking":readable, "signature":opaque});
            anthropic_sse(&[thinking, json!({"type":"text", "text":said})], None)
        } else if path.ends_with("/responses") {
            let done = |output: Value| {
                json!({"id":"r", "status":"completed", "model":"m",
                    "output":output})
            };
            if request.body_json::<Value>().unwrap()["stream"] != true {
                let text = json!({"type":"message", "role":"assistant",
                    "content":[{"type":"output_text", "text":said}]});
                return ResponseTemplate::new(200).set_body_json(done(json!([text])));
            }
            let item = json!({"type":"reasoning", "id":"rs", "encrypted_content":opaque,
                "summary":[{"type":"summary_text", "text":readable}]});
            sse_events(&[
                json!({"type":"response.output_item.done", "output_index":0, "item":item}),
                json!({"type":"response.output_text.delta", "delta":said}),
                json!({"type":"response.completed", "response":done(json!([item]))}),
            ])
        } else if path.ends_with("/chat/completions") {
            let delta = json!({"reasoning_content":readable, "content":said});
            let choice = json!({"index":0, "delta":delta, "finish_reason":"stop"});
            format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({ "choices":[choice] })
            )
        } else {
            let part = json!({"text":said, "thoughtSignature":opaque});
            let content = json!({"role":"model", "parts":[part]});
            let candidate = json!({"content":content, "finishReason":"STOP"});
            format!("data: {}\n\n", json!({ "candidates":[candidate] }))
        };
        ResponseTemplate::new(200)
            .insert_header("x-codex-turn-state", TURN_STATE)
            .set_body_raw(body, "text/event-stream")
    }
}

/// One request as its provider got it.
struct Sent {
    host: String,
    key: String,
    session: bool,
    body: Value,
}

impl Sent {
    fn to(&self) -> (&str, &str) {
        (&self.host, &self.key)
    }

    /// What this request repeats of the answers `issuer` gave.
    fn repeats(&self, issuer: (&str, &str)) -> Vec<&'static str> {
        let (body, issuer) = (self.body.to_string(), alias(issuer));
        let mut kinds = vec!["opaque", "readable", "said"];
        kinds.retain(|kind| body.contains(&format!("{kind}{issuer}")));
        kinds
    }
}

/// A stream of the wire that `path` belongs to, cut before its reply ends.
/// Without `said` it is cut while the model still thinks.
fn cut_reply(path: &str, readable: &str, said: Option<&str>) -> String {
    if path.ends_with("/messages") {
        let mut blocks = vec![json!({"type":"thinking", "thinking":readable})];
        blocks.extend(said.map(|said| json!({"type":"text", "text":said})));
        let mut reply = anthropic_sse(&blocks, None);
        reply.truncate(reply.rfind("event: content_block_stop").unwrap());
        return reply;
    }
    if path.ends_with("/responses") {
        let mut events =
            vec![json!({"type":"response.reasoning_summary_text.delta", "delta":readable})];
        events.extend(said.map(|said| json!({"type":"response.output_text.delta", "delta":said})));
        return sse_events(&events);
    }
    let mut deltas = vec![json!({ "reasoning_content":readable })];
    deltas.extend(said.map(|said| json!({ "content":said })));
    let chunk = |delta: Value| json!({"choices":[{"index":0, "delta":delta}]});
    let frames = deltas
        .into_iter()
        .map(|delta| format!("data: {}\n\n", chunk(delta)));
    frames.collect()
}

struct World {
    dir: Arc<tempfile::TempDir>,
    api: Api,
    state: AppState,
    provider: MockServer,
    outage: Hook,
    routing: Hook,
}

impl World {
    async fn new() -> Self {
        Self::boot(Arc::new(tempfile::tempdir().unwrap())).await
    }

    /// The runtime on the state stored in `dir`, with no API keys.
    async fn boot(dir: Arc<tempfile::TempDir>) -> Self {
        let mut config = test_config();
        config.skills.enabled = false;
        // Every turn is one answer, however often its request is rebuilt.
        config.tools.max_tool_rounds = 1;
        config.selfhost.codex_oauth = true;
        let store = dir.path().join("users.db");
        let (app, state) =
            test_app_on_user_store(config, dir.path(), &store, DEFAULT_CANVAS_ID).await;
        publish_custom_models(&state).await;
        let outage = Hook::default();
        let provider = MockServer::start().await;
        let answer = Mock::given(method("POST")).respond_with(Provider(outage.clone()));
        answer.mount(&provider).await;
        Self {
            dir,
            api: Api::login(&app, "owner").await,
            state,
            provider,
            outage,
            routing: Hook::default(),
        }
    }

    async fn agent(&self, title: &str) -> Agent {
        create_test_agent(&self.state.pool, title, None).await
    }

    fn set_key(&self, provider: ProviderName, key: &str) {
        let mut keys = self.state.provider_keys.write().unwrap();
        keys.set(provider, key.into());
    }

    /// Registers a gateway serving `model`; returns its id.
    async fn gateway(&self, host: &str, wire: &str, key: &str, model: &str) -> String {
        let pool = &self.state.pool;
        let id = provider(pool, host, &format!("https://{host}/v1/"), wire, Some(key)).await;
        user_model(pool, &id, model, model).await;
        publish_custom_models(&self.state).await;
        id
    }

    async fn codex(&self, login: Login<'_>) {
        let saved = login.save(&self.state.pool).await.unwrap();
        assert!(saved.is_some());
        publish_custom_models(&self.state).await;
    }

    fn executor(&self, model: &str) -> ExecutorContext {
        let keys = self.state.provider_keys.read().unwrap().clone();
        let routing = self.routing.clone();
        let routed = move || {
            routing.run();
        };
        let ctx = ExecutorContext {
            client: proxied_client_after(&self.state, &self.provider.uri(), routed),
            config: self.state.config.clone(),
            reasoning_effort: Arc::new("high".into()),
            ..test_executor(&self.state, model, "http://unused.invalid/")
        };
        *self.state.provider_keys.write().unwrap() = keys;
        ctx
    }

    /// Runs one turn of `agent` on `model`; the requests it made.
    async fn turn(&self, agent: &Agent, model: &str) -> Vec<Sent> {
        create_test_message(&self.state.pool, &agent.id, "go").await;
        self.sent_by(run_turn(&self.executor(model), agent)).await
    }

    async fn sent_by(&self, work: impl std::future::Future) -> Vec<Sent> {
        let requests = || async { self.provider.received_requests().await.unwrap() };
        let before = requests().await.len();
        work.await;
        let sent = requests().await;
        let sent = sent[before..].iter().map(|request| {
            let (host, key) = payee(request);
            Sent {
                host,
                key,
                session: request.headers.contains_key("session-id"),
                body: request.body_json().unwrap(),
            }
        });
        sent.collect()
    }

    /// Adds four long exchanges to `agent`'s history.
    async fn fill(&self, agent: &Agent) {
        let text = "lorem ipsum ".repeat(200);
        for _ in 0..4 {
            for role in [ChatRole::User, ChatRole::Assistant] {
                say(&self.state.pool, &agent.id, role, &text).await;
            }
        }
    }

    /// Compacts `agent`'s history on `model`; the requests that made.
    async fn compact(&self, agent: &Agent, model: &str, tail_tokens: usize) -> Vec<Sent> {
        let mut ctx = self.executor(model);
        ctx.context_config.compact_tail_tokens = tail_tokens;
        ctx.uploads_dir = self.dir.path().display().to_string();
        let compacted = async { ctx.compact(&agent.id, 5_000, None).await.unwrap() };
        self.sent_by(compacted).await
    }

    /// The only request of one turn, which must go to `to`.
    #[track_caller]
    fn ask<'a>(
        &'a self,
        agent: &'a Agent,
        model: &'a str,
        to: (&'a str, &'a str),
    ) -> impl std::future::Future<Output = Sent> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let mut sent = self.turn(agent, model).await;
            assert_eq!(sent.len(), 1, "{caller}");
            assert_eq!(sent[0].to(), to, "{caller}");
            sent.remove(0)
        }
    }

    /// Runs one turn on `model`, whose reply a priority message cuts short.
    async fn cut_turn(&self, agent: &Agent, model: &str, issuer: (&str, &str), text: bool) {
        // Repeated until every delta is long enough to be shown at once.
        let [readable, said] =
            ["readable", "said"].map(|kind| (kind.to_string() + &alias(issuer)).repeat(4));
        let last = if text { &said } else { &readable }.clone();
        let relay = axum::Router::new().fallback(async move |request: axum::extract::Request| {
            let said = text.then_some(said.as_str());
            let reply = cut_reply(request.uri().path(), &readable, said);
            let reply = futures::stream::once(async { Ok::<_, std::convert::Infallible>(reply) });
            let body = axum::body::Body::from_stream(reply.chain(futures::stream::pending()));
            ([("content-type", "text/event-stream")], body)
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });

        create_test_message(&self.state.pool, &agent.id, "go").await;
        let ctx = ExecutorContext {
            client: proxied_client_after(&self.state, &uri, || {}),
            ..self.executor(model)
        };
        let mut tap = Tap::new(&self.state.events, &[&agent.id]);
        let (interrupt, interrupts) = tokio::sync::watch::channel(None);
        let cut = async {
            while tap.next().await["content"] != last {}
            interrupt.send_replace(Some(InterruptCause::PriorityMessage));
        };
        let turn = async { tokio::join!(ctx.execute(agent.clone(), interrupts), cut).0 };
        let turn = tokio::time::timeout(WAIT_DEADLINE, turn).await;
        turn.expect("the reply was not cut").unwrap();
    }

    /// Runs `change` when the next request arrives, and fails that request.
    fn fail_next(&self, change: impl FnOnce(&AppState) + Send + 'static) {
        let state = self.state.clone();
        self.outage.set(move || change(&state));
    }

    /// Runs `change` once the next request is built and about to leave.
    fn on_routing(&self, change: impl FnOnce(&AppState) + Send + 'static) {
        let state = self.state.clone();
        self.routing.set(move || change(&state));
    }
}

/// Makes `gate.test` serve `model` from now on.
fn take_over(state: &AppState, model: &str) {
    let gate = ModelOverride {
        endpoint: Some("https://gate.test/v1/".into()),
        resolved_key: Some("sk-gate".into()),
        ..Default::default()
    };
    let mut overrides = state.models_overrides.write().unwrap();
    overrides.insert(model.into(), gate);
}

const OPENAI_A: (&str, &str) = ("api.openai.com", "sk-a");
const OPENAI_B: (&str, &str) = ("api.openai.com", "sk-b");
const GATE: (&str, &str) = ("gate.test", "sk-gate");
const OTHER: (&str, &str) = ("other.test", "sk-other");
/// Text of a turn, but nothing private or readable of its reasoning.
const TEXT: [&str; 1] = ["said"];
const OPAQUE: [&str; 2] = ["opaque", "said"];
const READABLE: [&str; 2] = ["readable", "said"];
const ALL: [&str; 3] = ["opaque", "readable", "said"];

#[tokio::test]
async fn a_new_api_key_gets_no_state_of_the_old_one() {
    for (provider, model, host, kept) in [
        (OpenAI, GPT, "api.openai.com", &ALL[..]),
        (
            Gemini,
            FLASH,
            "generativelanguage.googleapis.com",
            &OPAQUE[..],
        ),
    ] {
        let world = World::new().await;
        let agent = world.agent("a").await;
        let (a, b) = ((host, "sk-a"), (host, "sk-b"));
        world.set_key(provider, "sk-a");
        world.ask(&agent, model, a).await;
        world.set_key(provider, "sk-b");
        assert_eq!(world.ask(&agent, model, b).await.repeats(a), TEXT);
        let second = world.ask(&agent, model, b).await;
        assert_eq!(
            (second.repeats(a), second.repeats(b)),
            (TEXT.into(), kept.into())
        );
        world.set_key(provider, "sk-a");
        let back = world.ask(&agent, model, a).await;
        assert_eq!(
            (back.repeats(a), back.repeats(b)),
            (kept.into(), TEXT.into())
        );
    }
}

/// Anthropic takes thinking back from any account, and hosts that send their
/// reasoning in the open only get their own text back.
#[tokio::test]
async fn a_new_key_keeps_state_that_no_account_owns() {
    let world = World::new().await;
    for (provider, model, host, kept) in [
        (Anthropic, CLAUDE, "api.anthropic.com", &ALL[..]),
        (DeepSeek, R1, "api.deepseek.com", &READABLE[..]),
    ] {
        let agent = world.agent(model).await;
        world.set_key(provider, "sk-a");
        world.ask(&agent, model, (host, "sk-a")).await;
        world.set_key(provider, "sk-b");
        let sent = world.ask(&agent, model, (host, "sk-b")).await;
        assert_eq!(sent.repeats((host, "sk-a")), kept, "{model}");
    }
    let agent = world.agent("gateway").await;
    let id = world
        .gateway("gate.test", "openai_resp", "sk-gate", "qwen")
        .await;
    world.ask(&agent, "openai_resp::qwen", GATE).await;
    let (pool, install) = (&world.state.pool, test_credential_key());
    let url = "https://gate.test/v1";
    db::update_custom_provider(
        pool,
        &install,
        &id,
        "gate",
        url,
        "openai_resp",
        Some("sk-new"),
    )
    .await
    .unwrap();
    publish_custom_models(&world.state).await;
    let sent = world
        .ask(&agent, "openai_resp::qwen", ("gate.test", "sk-new"))
        .await;
    assert_eq!(sent.repeats(GATE), ALL);
}

#[tokio::test]
async fn an_edited_or_replaced_gateway_gets_none_of_the_old_state() {
    let world = World::new().await;
    let (pool, install) = (&world.state.pool, test_credential_key());
    let agent = world.agent("a").await;
    let model = "openai_resp::qwen";
    let id = world
        .gateway("gate.test", "openai_resp", "sk-gate", "qwen")
        .await;
    world.ask(&agent, model, GATE).await;

    let url = "https://moved.test/v1/";
    db::update_custom_provider(pool, &install, &id, "gate", url, "openai_resp", None)
        .await
        .unwrap();
    publish_custom_models(&world.state).await;
    let moved = ("moved.test", "sk-gate");
    assert_eq!(world.ask(&agent, model, moved).await.repeats(GATE), TEXT);

    db::delete_provider_with_credential(pool, &id)
        .await
        .unwrap();
    world
        .gateway("other.test", "openai_resp", "sk-other", "qwen")
        .await;
    let sent = world.ask(&agent, model, OTHER).await;
    assert_eq!(
        (sent.repeats(GATE), sent.repeats(moved)),
        (TEXT.into(), TEXT.into())
    );
}

#[tokio::test]
async fn codex_state_follows_the_account_and_never_reaches_the_api_key() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    let models = ["gpt-5.6"];
    let codex = |token| ("chatgpt.com", token);
    world.set_key(OpenAI, "sk-a");
    world.ask(&agent, GPT, OPENAI_A).await;

    world.codex(Login::sign_in("at-1", "rt-1", &models)).await;
    let sent = world.ask(&agent, GPT, codex("at-1")).await;
    assert_eq!(
        sent.repeats(OPENAI_A),
        TEXT,
        "a sign-in takes over the name"
    );
    assert!(sent.session);

    world.codex(Login::refresh("at-2", "rt-2", None)).await;
    let sent = world.ask(&agent, GPT, codex("at-2")).await;
    assert_eq!(
        sent.repeats(codex("at-1")),
        ALL,
        "a refresh keeps the account"
    );

    let sent = world.ask(&agent, BARE_GPT, OPENAI_A).await;
    assert_eq!(sent.repeats(OPENAI_A), ALL);
    assert_eq!(sent.repeats(codex("at-1")), TEXT);
    assert_eq!(sent.repeats(codex("at-2")), TEXT);
    assert!(!sent.session);

    let sent = world.ask(&agent, GPT, codex("at-2")).await;
    assert_eq!(sent.repeats(codex("at-1")), ALL);
    assert_eq!(sent.repeats(OPENAI_A), TEXT);

    let account = Some("acct-2");
    let login = Login::sign_in("at-3", "rt-3", &models);
    world.codex(Login { account, ..login }).await;
    let sent = world.ask(&agent, GPT, codex("at-3")).await;
    assert_eq!(sent.repeats(codex("at-1")), TEXT, "another account");
    assert_eq!(sent.repeats(codex("at-2")), TEXT);

    let login = Login::sign_in("at-4", "rt-4", &models);
    let account = None;
    world.codex(Login { account, ..login }).await;
    world.ask(&agent, GPT, codex("at-4")).await;
    let sent = world.ask(&agent, GPT, codex("at-4")).await;
    assert_eq!(sent.repeats(codex("at-3")), TEXT, "an unnamed account");
    assert_eq!(sent.repeats(codex("at-4")), TEXT, "may be anyone's");
}

#[tokio::test]
async fn a_gateway_that_speaks_a_providers_wire_is_another_destination() {
    for (provider, model, host, wire, kept) in [
        (
            Anthropic,
            CLAUDE,
            "api.anthropic.com",
            "anthropic",
            &ALL[..],
        ),
        (OpenAI, GPT, "api.openai.com", "openai_resp", &ALL[..]),
        (
            Gemini,
            FLASH,
            "generativelanguage.googleapis.com",
            "gemini",
            &OPAQUE[..],
        ),
        (DeepSeek, R1, "api.deepseek.com", "deepseek", &READABLE[..]),
    ] {
        let world = World::new().await;
        let agent = world.agent("a").await;
        let native = (host, "sk-native");
        world.set_key(provider, "sk-native");
        world.gateway("gate.test", wire, "sk-gate", "clone").await;
        let clone = format!("{wire}::clone");
        world.ask(&agent, model, native).await;
        let sent = world.ask(&agent, &clone, GATE).await;
        assert_eq!(sent.repeats(native), TEXT, "{wire}");
        let sent = world.ask(&agent, model, native).await;
        assert_eq!(
            (sent.repeats(native), sent.repeats(GATE)),
            (kept.into(), TEXT.into())
        );
    }
}

/// Reasoning in the open still says what another host's user asked it.
#[tokio::test]
async fn readable_reasoning_stays_with_its_openai_wire_host() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    world
        .gateway("gate.test", "openai", "sk-gate", "qwen")
        .await;
    world
        .gateway("other.test", "openai", "sk-other", "deepseek-v4")
        .await;
    world.ask(&agent, "openai::qwen", GATE).await;
    let sent = world.ask(&agent, "openai::deepseek-v4", OTHER).await;
    assert_eq!(sent.repeats(GATE), TEXT);
    let sent = world.ask(&agent, "openai::deepseek-v4", OTHER).await;
    assert_eq!(sent.repeats(OTHER), READABLE);
}

#[tokio::test]
async fn a_fork_or_copy_elsewhere_leaves_the_state_behind() {
    let world = World::new().await;
    let pool = &world.state.pool;
    let agent = world.agent("a").await;
    world.set_key(OpenAI, "sk-a");
    world
        .gateway("gate.test", "openai_resp", "sk-gate", "qwen")
        .await;
    world.ask(&agent, GPT, OPENAI_A).await;
    for (model, to, kept) in [
        ("openai_resp::qwen", GATE, &TEXT[..]),
        (GPT, OPENAI_A, &ALL[..]),
    ] {
        let copy =
            db::duplicate_persistent_agent(pool, &Default::default(), &agent, model, None).await;
        let sent = world.ask(&copy.unwrap(), model, to).await;
        assert_eq!(sent.repeats(OPENAI_A), kept, "copy on {model}");
        let bound = db::get_latest_history_rowid(pool, &agent.id).await.unwrap();
        let fork = db::create_ephemeral_agent(
            pool,
            "fork",
            None,
            Some(&agent.id),
            None,
            Some(model),
            None,
            None,
            &agent.id,
            bound,
        );
        let sent = world.ask(&fork.await.unwrap(), model, to).await;
        assert_eq!(sent.repeats(OPENAI_A), kept, "fork on {model}");
    }
}

#[tokio::test]
async fn a_change_between_two_attempts_rebuilds_the_request() {
    let world = World::new().await;
    let agent = world.agent("key").await;
    world.set_key(OpenAI, "sk-a");
    world.ask(&agent, GPT, OPENAI_A).await;
    world.fail_next(|state| {
        let mut keys = state.provider_keys.write().unwrap();
        keys.set(OpenAI, "sk-b".into());
    });
    let sent = world.turn(&agent, GPT).await;
    assert_eq!(
        sent.iter().map(Sent::to).collect::<Vec<_>>(),
        [OPENAI_A, OPENAI_B]
    );
    assert_eq!(sent[0].repeats(OPENAI_A), ALL);
    assert_eq!(sent[1].repeats(OPENAI_A), TEXT);
    let sent = world.ask(&agent, GPT, OPENAI_B).await;
    assert_eq!(sent.repeats(OPENAI_B), ALL, "the answer is the new key's");

    let agent = world.agent("slug").await;
    let codex = ("chatgpt.com", "at-1");
    world
        .codex(Login::sign_in("at-1", "rt-1", &["gpt-5.6"]))
        .await;
    world.ask(&agent, GPT, codex).await;
    world.fail_next(|state| {
        let mut overrides = state.models_overrides.write().unwrap();
        let entry = overrides.get_mut(GPT).unwrap();
        entry.resolved_key = Some("at-2".into());
        entry.account_id = Some("acct-2".into());
    });
    let sent = world.turn(&agent, GPT).await;
    let other = ("chatgpt.com", "at-2");
    assert_eq!(
        sent.iter().map(Sent::to).collect::<Vec<_>>(),
        [codex, other]
    );
    assert_eq!(sent[0].repeats(codex), ALL);
    assert_eq!(sent[1].repeats(codex), TEXT, "another account");

    world.fail_next(|state| take_over(state, GPT));
    let sent = world.turn(&agent, GPT).await;
    assert_eq!(sent.iter().map(Sent::to).collect::<Vec<_>>(), [other, GATE]);
    assert_eq!(sent[0].repeats(other), ALL);
    assert!(sent[0].session && sent[0].body.get("prompt_cache_key").is_some());
    assert_eq!(sent[1].repeats(other), TEXT);
    assert!(!sent[1].session && sent[1].body.get("prompt_cache_key").is_none());

    let agent = world.agent("prefix check").await;
    let native = ("api.anthropic.com", "sk-claude");
    world.set_key(Anthropic, "sk-claude");
    world.ask(&agent, CHECKED_CLAUDE, native).await;
    world.fail_next(|state| take_over(state, CHECKED_CLAUDE));
    let sent = world.turn(&agent, CHECKED_CLAUDE).await;
    assert_eq!(
        sent.iter().map(Sent::to).collect::<Vec<_>>(),
        [native, GATE]
    );
    assert_eq!(sent[0].repeats(native), ALL);
    assert_eq!(sent[1].repeats(native), TEXT);
    let checked = |sent: &Sent| sent.body.pointer("/thinking/block_binding").is_some();
    assert!(checked(&sent[0]) && !checked(&sent[1]));
}

#[tokio::test]
async fn a_change_while_a_request_leaves_is_for_the_next_request() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    world.set_key(OpenAI, "sk-a");
    world.ask(&agent, GPT, OPENAI_A).await;
    world.on_routing(|state| {
        let mut keys = state.provider_keys.write().unwrap();
        keys.set(OpenAI, "sk-b".into());
    });
    let sent = world.ask(&agent, GPT, OPENAI_A).await;
    assert_eq!(sent.repeats(OPENAI_A), ALL);
    let sent = world.ask(&agent, GPT, OPENAI_B).await;
    assert_eq!(
        sent.repeats(OPENAI_A),
        TEXT,
        "both answers are the old key's"
    );

    world.on_routing(|state| take_over(state, GPT));
    let sent = world.ask(&agent, GPT, OPENAI_B).await;
    assert_eq!(sent.repeats(OPENAI_B), ALL);
    let sent = world.ask(&agent, GPT, GATE).await;
    assert_eq!(sent.repeats(OPENAI_B), TEXT);
}

#[tokio::test]
async fn compaction_names_its_conversation_only_to_openai() {
    let world = World::new().await;
    world.set_key(OpenAI, "sk-a");
    world
        .codex(Login::sign_in("at-1", "rt-1", &["gpt-5.6"]))
        .await;
    world
        .gateway("gate.test", "openai_resp", "sk-gate", "qwen")
        .await;
    for (model, to, session, cached) in [
        (GPT, ("chatgpt.com", "at-1"), true, true),
        (BARE_GPT, OPENAI_A, false, true),
        ("openai_resp::qwen", GATE, false, false),
    ] {
        let agent = world.agent(model).await;
        world.fill(&agent).await;
        let sent = world.compact(&agent, model, 100).await;
        assert_eq!(sent.len(), 1, "{model}");
        assert_eq!(sent[0].to(), to);
        let key = sent[0].body.get("prompt_cache_key");
        assert_eq!((sent[0].session, key.is_some()), (session, cached));
    }
}

#[tokio::test]
async fn a_change_between_two_summary_attempts_rebuilds_the_summary() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    let models = ["gpt-5.6"];
    let codex = |token| ("chatgpt.com", token);
    world.codex(Login::sign_in("at-1", "rt-1", &models)).await;
    world.ask(&agent, GPT, codex("at-1")).await;
    world.fill(&agent).await;
    let copy =
        db::duplicate_persistent_agent(&world.state.pool, &Default::default(), &agent, GPT, None)
            .await;

    world.fail_next(|state| take_over(state, GPT));
    let sent = world.compact(&agent, GPT, 100).await;
    let paid: Vec<_> = sent.iter().map(Sent::to).collect();
    assert_eq!(paid, [codex("at-1"), GATE]);
    assert_eq!(sent[0].repeats(codex("at-1")), READABLE);
    assert!(sent[0].session && sent[0].body.get("prompt_cache_key").is_some());
    assert_eq!(sent[1].repeats(codex("at-1")), TEXT);
    assert!(!sent[1].session && sent[1].body.get("prompt_cache_key").is_none());

    publish_custom_models(&world.state).await;
    world.fail_next(|state| {
        let mut overrides = state.models_overrides.write().unwrap();
        let entry = overrides.get_mut(GPT).unwrap();
        entry.resolved_key = Some("at-2".into());
    });
    let sent = world.compact(&copy.unwrap(), GPT, 100).await;
    let paid: Vec<_> = sent.iter().map(Sent::to).collect();
    assert_eq!(paid, [codex("at-1"), codex("at-2")], "the same account");
    assert_eq!(sent[0].body.to_string(), sent[1].body.to_string());
}

#[tokio::test]
async fn a_summary_quotes_no_reasoning_of_another_destination() {
    const QWEN: &str = "openai_resp::qwen";
    let world = World::new().await;
    let (claude, deepseek) = (("api.anthropic.com", "sk-a"), ("api.deepseek.com", "sk-a"));
    world.set_key(Anthropic, "sk-a");
    world.set_key(DeepSeek, "sk-a");
    world
        .gateway("gate.test", "openai_resp", "sk-gate", "qwen")
        .await;
    world
        .gateway("other.test", "openai", "sk-other", "glm")
        .await;
    let agent = world.agent("summarized").await;
    world.ask(&agent, CLAUDE, claude).await;
    world.ask(&agent, R1, deepseek).await;
    world.ask(&agent, QWEN, GATE).await;
    world.fill(&agent).await;
    let sent = world.compact(&agent, QWEN, 100).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].repeats(claude), TEXT);
    assert_eq!(sent[0].repeats(deepseek), TEXT);
    assert_eq!(sent[0].repeats(GATE), READABLE);

    // The answer is the first row kept: whole, then as a plain text excerpt.
    for excerpt in [0, 1] {
        for (model, issuer) in [(R1, deepseek), (QWEN, GATE)] {
            let agent = world.agent(&format!("{model} {excerpt}")).await;
            world.fill(&agent).await;
            world.ask(&agent, model, issuer).await;
            let rows = db::get_history_messages(&world.state.pool, &agent.id);
            let rows = rows.await.unwrap();
            let answer = saturn::context::count_history_tokens(&rows[rows.len() - 1..]);
            let sent = world.compact(&agent, QWEN, answer - excerpt).await;
            assert_eq!(sent.len(), 1);
            if model == R1 {
                assert_eq!(sent[0].repeats(issuer), TEXT, "excerpt: {excerpt}");
            }
            let sent = world.ask(&agent, "openai::glm", OTHER).await;
            assert_eq!(sent.repeats(issuer), TEXT, "excerpt: {excerpt}");
        }
    }
}

/// Its thinking is not signed yet, so Anthropic would refuse it back; OpenAI
/// takes back only the encrypted state, which has not arrived either.
#[tokio::test]
async fn a_reply_cut_by_an_interrupt_keeps_its_reasoning_with_its_issuer() {
    for (provider, model, host, kept) in [
        (Anthropic, CLAUDE, "api.anthropic.com", false),
        (OpenAI, GPT, "api.openai.com", false),
        (DeepSeek, R1, "api.deepseek.com", true),
    ] {
        let world = World::new().await;
        world.set_key(provider, "sk-a");
        world
            .gateway("gate.test", "openai", "sk-gate", "deepseek-v4")
            .await;
        let issuer = (host, "sk-a");
        for text in [true, false] {
            let agent = world.agent(if text { "text" } else { "thought" }).await;
            world.cut_turn(&agent, model, issuer, text).await;
            let stored = db::get_history_messages(&world.state.pool, &agent.id).await;
            let stored = json!(stored.unwrap()).to_string();
            assert!(stored.contains("readable<"), "{model}: {stored}");

            let said: &[&str] = if text { &TEXT } else { &[] };
            let sent = world.ask(&agent, "openai::deepseek-v4", GATE).await;
            assert_eq!(sent.repeats(issuer), said, "{model}");
            let sent = world.ask(&agent, model, issuer).await;
            let readable: &[&str] = if kept { &["readable"] } else { &[] };
            assert_eq!(sent.repeats(issuer), [readable, said].concat(), "{model}");
            let empty = json!([]);
            let messages = sent.body["messages"].as_array().into_iter().flatten();
            for message in messages.filter(|message| message["role"] == "assistant") {
                assert_ne!(message["content"], empty, "{model}: {message}");
            }
        }
    }
}

#[tokio::test]
async fn a_token_refresh_between_two_attempts_resends_the_same_bytes() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    world
        .codex(Login::sign_in("at-1", "rt-1", &["gpt-5.6"]))
        .await;
    world.ask(&agent, GPT, ("chatgpt.com", "at-1")).await;
    world.fail_next(|state| {
        let mut overrides = state.models_overrides.write().unwrap();
        let entry = overrides.get_mut(GPT).unwrap();
        entry.resolved_key = Some("at-2".into());
    });
    let sent = world.turn(&agent, GPT).await;
    let paid: Vec<_> = sent.iter().map(Sent::to).collect();
    assert_eq!(paid, [("chatgpt.com", "at-1"), ("chatgpt.com", "at-2")]);
    assert_eq!(sent[0].body.to_string(), sent[1].body.to_string());
    assert_eq!(sent[1].repeats(("chatgpt.com", "at-1")), ALL);
}

#[tokio::test]
async fn a_restart_keeps_every_binding() {
    let world = World::new().await;
    let agent = world.agent("a").await;
    world
        .codex(Login::sign_in("at-1", "rt-1", &["gpt-5.6"]))
        .await;
    let codex = ("chatgpt.com", "at-1");
    world.ask(&agent, GPT, codex).await;
    world.set_key(OpenAI, "sk-a");
    world.ask(&agent, BARE_GPT, OPENAI_A).await;

    let mut world = World::boot(world.dir.clone()).await;
    world.set_key(OpenAI, "sk-a");
    let sent = world.ask(&agent, GPT, codex).await;
    assert_eq!(
        (sent.repeats(codex), sent.repeats(OPENAI_A)),
        (ALL.into(), TEXT.into())
    );
    let sent = world.ask(&agent, BARE_GPT, OPENAI_A).await;
    assert_eq!(
        (sent.repeats(codex), sent.repeats(OPENAI_A)),
        (TEXT.into(), ALL.into())
    );

    let mut config = (*world.state.config).clone();
    config.credentials.key = Some("another install's key".into());
    world.state.config = Arc::new(config);
    let sent = world.ask(&agent, GPT, codex).await;
    assert_eq!(sent.repeats(codex), TEXT, "an install only knows its own");
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_secret_is_stored_or_logged_and_no_state_is_shown() {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("saturn=trace,genai=trace")
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // While one dispatcher exists, other tests' threads can turn a callsite off.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());

    let world = World::new().await;
    let agent = world.agent("a").await;
    let mut tap = Tap::new(&world.state.events, &[&agent.id]);
    let [key, access, refresh] = ["sk-openai-secret", "codex-access", "codex-refresh"];
    world.set_key(OpenAI, key);
    world.ask(&agent, BARE_GPT, ("api.openai.com", key)).await;
    world
        .codex(Login::sign_in(access, refresh, &["gpt-5.6"]))
        .await;
    // The retries of a reply that breaks off return the state it came with.
    let cut = ResponseTemplate::new(200)
        .insert_header("x-codex-turn-state", TURN_STATE)
        .set_body_raw("", "text/event-stream");
    let cut = Mock::given(method("POST")).respond_with(cut);
    let cut = cut.up_to_n_times(1).with_priority(1);
    cut.mount(&world.provider).await;
    world.fail_next(|_| {});
    assert_eq!(world.turn(&agent, GPT).await.len(), 3);
    for retry in &world.provider.received_requests().await.unwrap()[2..] {
        assert_eq!(retry.headers["x-codex-turn-state"], TURN_STATE);
    }

    let uri = format!("/api/v1/agents/{}/history", agent.id);
    let shown = [world.api.get(&uri).await.ok(), json!(tap.drain_history())];
    for shown in shown.map(|shown| shown.to_string()) {
        assert!(
            shown.contains("readable<") && shown.contains("said<"),
            "{shown}"
        );
        assert!(
            !shown.contains("opaque<") && !shown.contains("provenance"),
            "{shown}"
        );
    }

    let sql = "SELECT json_group_array(json(message_json)) FROM agent_history WHERE agent_id = ?";
    let stored: String = scalar(&world.state.pool, sql, &[&agent.id]).await;
    let stored: Value = serde_json::from_str(&stored).unwrap();
    let rows = stored.as_array().unwrap().iter();
    let markers: Vec<&Value> = rows
        .flat_map(|row| row["content"].as_array().unwrap())
        .map(|part| &part["Custom"]["data"])
        .filter(|data| data["type"] == "saturn_reasoning_provenance")
        .collect();
    assert_eq!(markers.len(), 2);
    assert!(!json!(stored).to_string().contains(TURN_STATE));
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains(&agent.id), "nothing was captured");
    for marker in markers {
        assert_eq!(marker["binding"].as_str().unwrap().len(), 32);
        for secret in [key, access, "acct-1", "api.openai.com", "chatgpt.com"] {
            assert!(!marker.to_string().contains(secret), "{marker}");
        }
    }
    assert!(!logged.contains("opaque<"));
    for line in logged.lines() {
        for secret in [
            key,
            access,
            refresh,
            "acct-1",
            TURN_STATE,
            TEST_CREDENTIAL_KEY,
        ] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}
