//! OpenAI selections end to end: listing → catalog row → dispatcher → the
//! request built for the real endpoint, captured by a loopback HTTP proxy.

use super::*;
use crate::common::{
    agent_row, create_test_message, openai_chat_sse, say, scalar, sse_events, test_config,
    test_executor,
};
use crate::support::dispatcher_deps;
use genai::chat::ChatRole;
use genai::resolver::{Endpoint, ServiceTargetResolver};
use genai::ServiceTarget;
use saturn::approval::classifier::communication_content_prompt;
use saturn::db::AgentStatus;
use saturn::executor::ExecutorContext;

#[path = "../../support/codex.rs"]
mod codex;

const TIERS: &str = "/api/v1/settings/tier-models";
const JUDGE: &str = "/api/v1/settings/tool-approval";

/// Listed ids that Responses serves: the row is the id itself.
const RESPONSES: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-astra",
    "gpt-6.2-sol",
    "gpt-6.1-terra",
    "gpt-6.1-sol",
    "gpt-6-astra",
    "gpt-6-luna",
    "gpt-6-cyber",
    "gpt-5.6-sol",
    "gpt-5.6-cyber",
    "gpt-5.5",
    "gpt-5.5-2026-04-23",
    "gpt-5.5-pro",
    "gpt-5.4-mini",
    "gpt-5.3-codex",
    "gpt-5.2",
    "gpt-5.1-2025-11-13",
    "gpt-5.1-codex-max",
    "gpt-5-pro",
];

/// Every other usable id gets an `openai::` row, with the effort sent for an
/// agent that sets none.
const CHAT: &[(&str, Option<&str>)] = &[
    ("o3", Some("medium")),
    ("o3-mini-2025-01-31", Some("medium")),
    ("o4-mini-2025-04-16", Some("medium")),
    ("o1", Some("medium")),
    ("o1-2024-12-17", Some("medium")),
    ("gpt-4.1-2025-04-14", None),
    ("gpt-4o", None),
    ("gpt-4o-2024-11-20", None),
    ("gpt-4o-mini", None),
    ("gpt-4-turbo", None),
    ("gpt-3.5-turbo", None),
    ("chat-latest", None),
    ("gpt-rosalind-research", None),
    ("unknown-model", None),
    ("ft:gpt-4o:live-org:tts:id", None),
];

/// Listed ids that cannot back an agent.
const UNSUPPORTED: &[&str] = &[
    "whisper-1",
    "tts-1-hd",
    "gpt-4o-mini-tts",
    "dall-e-3",
    "gpt-image-1",
    "gpt-image-2.6-flare",
    "text-embedding-3-large",
    "omni-moderation-latest",
    "gpt-4o-audio-preview",
    "gpt-audio-1.5",
    "gpt-4o-realtime-preview",
    "gpt-realtime-2.1",
    "gpt-live-1.2",
    "gpt-live-transcribe",
    "gpt-4o-transcribe",
    "gpt-4o-search-preview",
    "gpt-3.5-turbo-instruct",
    "davinci-002",
    "ft:davinci-002:acme::id",
    "babbage-002",
    "davinci:ft-acme-2023-01-01",
    "computer-use-preview",
    "sora-2",
    "sora-2-pro",
    // ChatGPT-tuned: no tool calls.
    "chatgpt-4o-latest",
    "gpt-5-chat-latest",
    // Responses-only lines that genai sends to Chat.
    "codex-mini-latest",
    "o1-mini",
    "o1-preview",
    "o1-pro",
    "o3-deep-research",
];

/// Answers either protocol, streamed or not, with the text `done`.
struct Provider;

impl Respond for Provider {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let responses = request.url.path().ends_with("/responses");
        let streamed = request.body_json::<Value>().unwrap()["stream"] == true;
        let output = json!([{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "done"}]}]);
        let response =
            json!({"id": "r", "status": "completed", "model": "fixture", "output": output});
        let body = match (responses, streamed) {
            (true, true) => sse_events(&[
                json!({"type": "response.output_text.delta", "item_id": "m", "output_index": 0,
                    "content_index": 0, "delta": "done"}),
                json!({"type": "response.completed", "response": response}),
            ]),
            (true, false) => response.to_string(),
            (false, true) => openai_chat_sse("done", &[]),
            (false, false) => json!({"id": "c", "object": "chat.completion", "created": 1,
                "model": "fixture", "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "done"}}]})
            .to_string(),
        };
        let kind = if streamed {
            "text/event-stream"
        } else {
            "application/json"
        };
        ResponseTemplate::new(200).set_body_raw(body, kind)
    }
}

/// One request as the provider saw it.
#[derive(Clone, Debug, PartialEq)]
struct Sent {
    host: String,
    path: String,
    auth: String,
    body: Value,
}

impl Sent {
    fn of(request: &Request) -> Self {
        Self {
            host: request.url.host_str().unwrap().to_string(),
            path: request.url.path().to_string(),
            auth: request.headers["authorization"].to_str().unwrap().into(),
            body: request.body_json().unwrap(),
        }
    }

    /// The request without the conversation, which grows with every turn.
    fn shape(&self) -> Self {
        let mut sent = self.clone();
        let body = sent.body.as_object_mut().unwrap();
        body.retain(|key, _| !matches!(key.as_str(), "input" | "messages" | "instructions"));
        sent
    }

    fn conversation(&self) -> &[Value] {
        let messages = self.body.get("messages").or(self.body.get("input"));
        messages.unwrap().as_array().unwrap()
    }
}

/// A canvas whose only credential is the OpenAI API key `sk-<user>`.
struct Lab {
    api: Api,
    state: AppState,
    key: String,
    listing: MockServer,
    provider: MockServer,
}

impl Lab {
    async fn new(user: &str, listed: &[&str]) -> Self {
        let (url, listing) = mock_api(MODELS, 200, vec![openai_page(listed)]).await;
        let mut config = test_config();
        config.discovery.openai_models_url = url;
        config.skills.enabled = false;
        config.skills.scout.enabled = false;
        config.tools.scout_interval_turns = 0;
        config.selfhost.codex_oauth = true;
        let (api, state) = app_as(config, user).await;
        let provider = MockServer::start().await;
        let answer = Mock::given(method("POST")).respond_with(Provider);
        answer.mount(&provider).await;
        let key = format!("sk-{user}");
        set_key(&state, ProviderName::OpenAI, &key);
        Self {
            api,
            state,
            key,
            listing,
            provider,
        }
    }

    async fn discover(&self) {
        let uri = "/api/v1/provider-keys/openai/discover";
        self.api.post(uri, json!({})).await.ok();
    }

    /// An agent on `model`, created the way a picker does.
    async fn agent(&self, model: &str, effort: Option<&str>) -> String {
        let title = uuid::Uuid::new_v4().to_string();
        let body = json!({"title": title, "model": model, "reasoning_effort": effort});
        let created = self.api.post("/api/v1/agents", body).await;
        created.is(StatusCode::CREATED)["id"]
            .as_str()
            .unwrap()
            .into()
    }

    /// Saturn's own routing and credentials, with every connection made to
    /// `provider` as an HTTP proxy so the real host stays in the request.
    fn client(&self) -> genai::Client {
        let ServiceTargetResolver::ResolverFn(real) = saturn::config::build_service_target_resolver(
            self.state.models_overrides.clone(),
            self.state.provider_keys.clone(),
        ) else {
            unreachable!("Saturn installs the synchronous resolver")
        };
        let resolver = ServiceTargetResolver::from_resolver_fn(move |target| {
            let mut target: ServiceTarget = real.exec_fn(target)?;
            let plain = target.endpoint.base_url().replacen("https:", "http:", 1);
            target.endpoint = Endpoint::from_owned(plain);
            Ok(target)
        });
        let proxy = reqwest013::Proxy::all(self.provider.uri()).unwrap();
        let http = reqwest013::Client::builder().proxy(proxy).build().unwrap();
        genai::Client::builder()
            .with_reqwest(http)
            .with_service_target_resolver(resolver)
            .build()
            .unwrap()
    }

    /// An executor on `model` whose requests reach `provider`.
    fn executor(&self, model: &str) -> ExecutorContext {
        let mut ctx = test_executor(&self.state, model, "http://unused.invalid/");
        set_key(&self.state, ProviderName::OpenAI, &self.key);
        ctx.client = self.client();
        ctx.discovered_models = self.state.discovered_models.clone();
        ctx
    }

    /// Compacts a long conversation of a new agent on `model`.
    async fn compact(&self, model: &str) {
        let agent = self.agent(model, None).await;
        for _ in 0..4 {
            let text = "lorem ipsum ".repeat(200);
            say(&self.state.pool, &agent, ChatRole::User, &text).await;
            say(&self.state.pool, &agent, ChatRole::Assistant, &text).await;
        }
        let mut ctx = self.executor(model);
        ctx.context_config.compact_tail_tokens = 100;
        let uploads = tempfile::tempdir().unwrap();
        ctx.uploads_dir = uploads.path().display().to_string();
        ctx.compact(&agent, 5_000, None).await.unwrap();
    }

    /// Runs one dispatched turn of each agent to its end; the requests each
    /// one made, in order.
    async fn turns(&self, agents: &[String]) -> Vec<Vec<Sent>> {
        let before = requests(&self.provider).await.len();
        let ctx = self.executor("openai::gpt-4o");
        let mut deps = dispatcher_deps(&self.state, &ctx, (*self.state.config).clone());
        deps.resolved_tiers = self.state.tiers.clone();
        self.state.dispatcher_cap.store(64, Ordering::Relaxed);
        let answers = |id: String| async move {
            let sql = "SELECT COUNT(*) FROM agent_history \
                       WHERE agent_id = ? AND from_label = 'self' AND message_json LIKE '%done%'";
            scalar::<i64>(&self.state.pool, sql, &[&id]).await
        };
        let mut wanted = Vec::new();
        for id in agents {
            wanted.push(answers(id.clone()).await + 1);
            create_test_message(&self.state.pool, id, "go").await;
        }
        let dispatcher = tokio::spawn(saturn::dispatcher::run_dispatcher(deps));
        for (id, wanted) in agents.iter().zip(wanted) {
            wait_until("the reply is stored", Duration::from_secs(60), || async {
                let agent = agent_row(&self.state.pool, id).await;
                assert_eq!(agent.error_message, None, "{:?}", agent.model);
                agent.status == AgentStatus::Idle && answers(id.clone()).await == wanted
            })
            .await;
        }
        dispatcher.abort();
        let sent: Vec<Sent> = requests(&self.provider).await[before..]
            .iter()
            .map(Sent::of)
            .collect();
        let made_by = |id: &String| {
            let mine = sent.iter().filter(|s| s.body["prompt_cache_key"] == **id);
            mine.cloned().collect()
        };
        agents.iter().map(made_by).collect()
    }

    /// The only request of each agent's next turn.
    async fn turn_each(&self, agents: &[String]) -> Vec<Sent> {
        let turns = self.turns(agents).await;
        turns
            .into_iter()
            .map(|mut turn| {
                assert_eq!(turn.len(), 1, "one request per turn");
                turn.remove(0)
            })
            .collect()
    }

    /// The `reasoning` of each request that one turn of `agent` makes.
    async fn reasoning(&self, agent: &str) -> Vec<Value> {
        let sent = self.turns(&[agent.to_string()]).await.remove(0);
        for request in &sent {
            let (body, first) = (&request.body, &sent[0].body);
            let input = (body["input"].to_string(), first["input"].to_string());
            assert_eq!(input.0, input.1, "a resend carries the same input bytes");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        }
        sent.iter().map(|s| s.body["reasoning"].clone()).collect()
    }

    async fn catalog(&self) -> Vec<Value> {
        let uri = "/api/v1/provider-keys/openai/models";
        let body = self.api.get(uri).await.ok();
        body["models"].as_array().unwrap().clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_selectable_row_reaches_the_protocol_that_runs_its_tools() {
    let mut listed = RESPONSES.to_vec();
    listed.extend(CHAT.iter().map(|(id, _)| *id));
    listed.extend(UNSUPPORTED);
    listed.extend(["gpt-5.5", "gpt-4o"]);
    let lab = Lab::new("routing", &listed).await;
    lab.discover().await;

    let responses = RESPONSES.iter().map(|id| (*id, id.to_string()));
    let chat = CHAT.iter().map(|(id, _)| (*id, format!("openai::{id}")));
    let expected: Vec<(&str, String)> = responses.chain(chat).collect();
    let rows = lab.state.discovered_models.read().unwrap().clone();
    let ids: Vec<(&str, String)> = rows
        .iter()
        .map(|m| (m.display_name.as_str(), m.id.clone()))
        .collect();
    assert_eq!(ids, expected, "one row per usable id, in listing order");
    for row in &rows {
        assert_eq!(row.provider, ProviderName::OpenAI);
        assert_eq!((row.max_input_tokens, row.max_output_tokens), (None, None));
    }

    let mut agents = Vec::new();
    for (_, row) in &expected {
        agents.push(lab.agent(row, None).await);
    }
    let sent = lab.turn_each(&agents).await;
    for ((listed, _), sent) in expected.iter().zip(&sent) {
        assert_eq!(sent.host, "api.openai.com", "{listed}");
        assert_eq!(sent.auth, "Bearer sk-routing", "{listed}");
        assert_eq!(sent.body["model"], *listed);
        assert_eq!(sent.body["stream"], true, "{listed}");
        assert!(!sent.body["tools"].as_array().unwrap().is_empty());
    }
    let (responses, chat) = sent.split_at(RESPONSES.len());
    for (id, Sent { path, body, .. }) in RESPONSES.iter().zip(responses) {
        // A genai that stops routing the bare id here would send it to Ollama.
        assert_eq!(path, "/v1/responses", "{id}");
        assert!(body["input"].is_array(), "{id}");
        assert_eq!(body.get("messages"), None, "{id}");
        let effort = if *id == "gpt-5-pro" { "high" } else { "medium" };
        let reasoning = json!({"effort": effort, "summary": "detailed"});
        assert_eq!(body["reasoning"], reasoning, "{id}");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }
    for ((id, effort), Sent { path, body, .. }) in CHAT.iter().zip(chat) {
        assert_eq!(path, "/v1/chat/completions", "{id}");
        assert!(body["messages"].is_array(), "{id}");
        assert_eq!(
            body.get("reasoning_effort"),
            effort.map(Value::from).as_ref()
        );
        for absent in ["input", "reasoning", "include"] {
            assert_eq!(body.get(absent), None, "{id}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_effort_setting_sends_what_the_model_accepts() {
    const LEVELS: [&str; 6] = ["off", "low", "medium", "high", "xhigh", "max"];
    // The effort sent for each level; `-` is an omitted field.
    let bare = [
        ("gpt-5.1", "none low medium high high high"),
        ("gpt-5.5", "none low medium high xhigh xhigh"),
        ("gpt-6-sol", "none low medium high xhigh max"),
        ("gpt-6.3-astra", "low low medium high xhigh max"),
        ("gpt-5.5-pro", "medium medium medium high xhigh xhigh"),
    ];
    // A namespaced id keeps its own effort mapping.
    let namespaced = [
        ("openai::gpt-5.5", "- low medium high high high"),
        ("openai_resp::gpt-5.5", "- low medium high xhigh max"),
    ];
    let lab = Lab::new("efforts", &bare.map(|(id, _)| id)).await;
    lab.discover().await;
    let table = [&bare[..], &namespaced].concat();
    let mut agents = Vec::new();
    for (model, _) in &table {
        for level in LEVELS {
            agents.push(lab.agent(model, Some(level)).await);
        }
    }
    let rows = models(&lab.api).await;
    let sent = lab.turn_each(&agents).await;
    for ((model, expected), sent) in table.iter().zip(sent.chunks(LEVELS.len())) {
        let effort = |sent: &Sent| {
            let effort = sent.body["reasoning"].get("effort");
            let effort = effort.or(sent.body.get("reasoning_effort"));
            effort.map_or("-", |e| e.as_str().unwrap()).to_string()
        };
        let sent: Vec<String> = sent.iter().map(effort).collect();
        assert_eq!(sent.join(" "), *expected, "{model}");
        if !model.contains("::") {
            let exact = |(level, sent): &(&str, &String)| {
                *sent == level || (*level, sent.as_str()) == ("off", "none")
            };
            let exact = LEVELS.into_iter().zip(&sent).filter(exact);
            let exact: Vec<&str> = exact.map(|(level, _)| level).collect();
            let offered = &with_id(&rows, model)[0]["reasoning_efforts"];
            assert_eq!(*offered, json!(exact), "{model} offers what it can send");
        }
    }

    // A tier without an effort leaves OpenAI's default in place.
    {
        let mut tiers = lab.state.tiers.write().unwrap();
        tiers.cheap = "gpt-5.5".into();
        tiers.powerful = "gpt-6.3-astra".into();
        tiers.efforts = Default::default();
    }
    for model in ["gpt-5.5", "gpt-6.3-astra"] {
        let agent = lab.agent(model, None).await;
        let unset = json!({"summary": "detailed"});
        assert_eq!(lab.reasoning(&agent).await, [unset], "{model}");
    }
}

/// Bookkeeping requests run on the lowest effort and never ask for a summary.
#[tokio::test]
async fn compaction_and_judges_think_least_and_ask_for_no_summary() {
    let lab = Lab::new("bookkeeping", &["gpt-5.5", "gpt-6.3-astra"]).await;
    lab.discover().await;
    for (model, effort) in [("gpt-5.5", "none"), ("gpt-6.3-astra", "low")] {
        lab.compact(model).await;
        judge(&lab, model).await.unwrap();

        let sent = requests(&lab.provider).await;
        assert_eq!(sent.len(), 2, "one summary, one judgment");
        for request in &sent {
            let sent = Sent::of(request);
            assert_eq!(sent.path, "/v1/responses", "{model}");
            assert_eq!(sent.body["reasoning"], json!({ "effort": effort }));
            assert_eq!(sent.body.get("include"), None, "{model}");
        }
        lab.provider.reset().await;
        let answer = Mock::given(method("POST")).respond_with(Provider);
        answer.mount(&lab.provider).await;
    }
}

/// One judgment by the approval judge pinned to `model`; `None` if unroutable.
async fn judge(lab: &Lab, model: &str) -> Option<String> {
    let state = &lab.state;
    let (judges, _) = saturn::executor::launch_classifiers(
        lab.client(),
        state.provider_keys.clone(),
        state.models_overrides.clone(),
        state.model_context.clone(),
        state.discovered_models.clone(),
        state.config.clone(),
        state.tiers.clone(),
    );
    let judge = judges().resolve.unwrap()(model)?;
    Some(
        judge
            .complete(communication_content_prompt("hi"))
            .await
            .unwrap(),
    )
}

/// A pin that names its wire keeps its request, label, effort control and
/// judge when the catalog lists only the bare id.
#[tokio::test(flavor = "multi_thread")]
async fn older_spellings_keep_working_after_the_refresh() {
    const PINS: [&str; 4] = [
        "openai::gpt-4o",
        "openai::gpt-5.5",
        "openai_resp::gpt-5.2",
        "openai_resp::gpt-4o",
    ];
    let lab = Lab::new("older", &["gpt-4o", "gpt-5.5", "gpt-5.2"]).await;
    let old = |id: &str| {
        let name = id.rsplit("::").next().unwrap();
        listed(ProviderName::OpenAI, id, name, None)
    };
    seed(&lab.state, PINS.iter().map(|id| old(id)).collect());
    let mut agents = Vec::new();
    for pin in PINS {
        agents.push(lab.agent(pin, None).await);
    }
    let tier = json!({"powerful": "openai::gpt-5.5"});
    lab.api.post(TIERS, tier).await.is(StatusCode::NO_CONTENT);

    let mut seen = Vec::new();
    let mut spoken: Vec<Sent> = Vec::new();
    for refreshed in [false, true] {
        if refreshed {
            lab.discover().await;
            let listed = lab.state.discovered_models.read().unwrap().clone();
            let ids: Vec<&str> = listed.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["openai::gpt-4o", "gpt-5.5", "gpt-5.2"]);
        }
        let rows = models(&lab.api).await;
        let rows = PINS.map(|pin| with_id(&rows, pin)[0].clone());
        let sent = lab.turn_each(&agents).await;
        for (before, after) in spoken.iter().zip(&sent) {
            let before = before.conversation();
            assert_eq!(before, &after.conversation()[..before.len()]);
        }
        let turns: Vec<Sent> = sent.iter().map(Sent::shape).collect();
        spoken = sent;
        let before = requests(&lab.provider).await.len();
        for pin in PINS {
            let second_layer = json!({"second_layer": {"enabled": true, "model": pin}});
            let saved = lab.api.put(JUDGE, second_layer).await.ok();
            assert_eq!(saved.get("second_layer_unroutable"), None, "{pin}");
            judge(&lab, pin).await.expect(pin);
        }
        let judged = &requests(&lab.provider).await[before..];
        let judged: Vec<Sent> = judged.iter().map(|r| Sent::of(r).shape()).collect();
        assert_eq!(judged.len(), PINS.len());
        for (pin, sent) in PINS.iter().zip(&turns) {
            let responses = pin.starts_with("openai_resp::");
            assert_eq!(sent.path.ends_with("/responses"), responses, "{pin}");
            let summary = &sent.body["reasoning"]["summary"];
            assert_eq!(summary == "detailed", responses, "{pin}");
        }
        assert!(rows.iter().all(|row| row["dispatchable"] == true));
        seen.push((rows, turns, judged, lab.api.get(TIERS).await.ok()));
    }
    let after = seen.pop().unwrap();
    assert_eq!(seen.pop().unwrap(), after);
    assert_eq!(after.3["powerful"], "openai::gpt-5.5");
    for (pin, agent) in PINS.iter().zip(&agents) {
        let edit = json!({"model": pin, "reasoning_effort": "high"});
        let uri = format!("/api/v1/agents/{agent}");
        assert_eq!(lab.api.put(&uri, edit).await.ok()["model"], *pin);
    }

    // Once nothing names an old spelling it is no longer offered.
    let sql = "UPDATE agents SET model = 'gpt-5.5'";
    exec(&lab.state.pool, sql, &[]).await;
    let cheap = json!({"second_layer": {"enabled": true, "model": "cheap"}});
    lab.api.put(JUDGE, cheap).await.ok();
    let rows = models(&lab.api).await;
    let openai: Vec<&Value> = rows.iter().filter(|m| m["provider"] == "openai").collect();
    let ids: Vec<&Value> = openai.iter().map(|m| &m["id"]).collect();
    assert_eq!(
        ids,
        ["openai::gpt-4o", "gpt-5.5", "gpt-5.2", "openai::gpt-5.5"],
        "a tier still names the last one"
    );
}

/// Each place that can name a model keeps an older spelling listed for as long
/// as it names it.
#[tokio::test]
async fn every_kind_of_pin_keeps_its_older_spelling_listed() {
    const PIN: &str = "openai::gpt-5.5";
    let lab = Lab::new("pins", &["gpt-5.5"]).await;
    lab.discover().await;
    let shown = || async { with_id(&models(&lab.api).await, PIN).len() };
    let agent = format!("/api/v1/agents/{}", lab.agent("gpt-5.5", None).await);
    let scout = |kind: &str| format!("/api/v1/settings/scouts/{kind}/model");
    let judge = |model: &str| json!({"second_layer": {"enabled": true, "model": model}});
    let model = |model: Value| json!({ "model": model });
    for (uri, pin, clear) in [
        (agent.clone(), model(json!(PIN)), model(json!("gpt-5.5"))),
        (
            agent.clone(),
            json!({"skill_scout_model": PIN}),
            json!({"skill_scout_model": null}),
        ),
        (
            agent.clone(),
            json!({"tool_scout_model": PIN}),
            json!({"tool_scout_model": null}),
        ),
        (
            agent.clone(),
            json!({"approval_scout_model": PIN}),
            json!({"approval_scout_model": null}),
        ),
        (scout("skill"), model(json!(PIN)), model(Value::Null)),
        (scout("tool"), model(json!(PIN)), model(Value::Null)),
        (scout("approval"), model(json!(PIN)), model(json!("cheap"))),
        (JUDGE.to_string(), judge(PIN), judge("cheap")),
    ] {
        assert_eq!(shown().await, 0, "before {uri} {pin}");
        for (body, rows) in [(&pin, 1), (&clear, 0)] {
            let saved = lab.api.put(&uri, body.clone()).await.status;
            assert!(saved.is_success(), "{uri} {body}: {saved}");
            assert_eq!(shown().await, rows, "{uri} {body}");
        }
    }
    lab.agent(PIN, None).await;
    assert_eq!(shown().await, 1);
    let sql = "UPDATE agents SET status = 'terminated' WHERE model = ?";
    exec(&lab.state.pool, sql, &[PIN]).await;
    assert_eq!(shown().await, 0, "a terminated agent keeps nothing listed");
}

/// A model the user hid stays hidden under its new spelling and can be shown
/// again; the new spelling is not marked as a new model.
#[tokio::test]
async fn hidden_and_new_marks_follow_a_respelled_model() {
    let listing = ["gpt-5.5", "gpt-5.2", "gpt-6-sol", "gpt-5.1"];
    let lab = Lab::new("marks", &listing).await;
    let old = |id: &str, name: &str| listed(ProviderName::OpenAI, id, name, None);
    seed(
        &lab.state,
        vec![
            old("openai::gpt-5.5", "gpt-5.5"),
            old("openai::gpt-5.2", "gpt-5.2"),
            old("openai_resp::gpt-5.2", "gpt-5.2"),
            old("openai_resp::gpt-5.1", "gpt-5.1"),
        ],
    );
    let mut hidden = db::HiddenModels::new();
    let ids = ["openai::gpt-5.5", "openai_resp::gpt-5.1"];
    hidden.insert("openai".into(), ids.map(String::from).to_vec());
    db::set_hidden_models(&lab.state.pool, &hidden)
        .await
        .unwrap();
    lab.discover().await;

    let marks = |rows: Vec<Value>| -> Vec<(String, bool, bool, bool)> {
        let flag = |row: &Value, key: &str| row[key].as_bool().unwrap();
        rows.iter()
            .map(|row| {
                let id = row["id"].as_str().unwrap().to_string();
                (
                    id,
                    flag(row, "hidden"),
                    flag(row, "new"),
                    flag(row, "retired"),
                )
            })
            .collect()
    };
    let mark = |id: &str, hidden, new| (id.to_string(), hidden, new, false);
    let expected = [
        mark("gpt-5.5", true, false),
        mark("gpt-5.2", false, false),
        mark("gpt-6-sol", false, true),
        mark("gpt-5.1", true, false),
    ];
    assert_eq!(marks(lab.catalog().await), expected);
    let rows = models(&lab.api).await;
    assert!(with_id(&rows, "gpt-5.5").is_empty());
    assert!(with_id(&rows, "gpt-5.1").is_empty());

    let uri = "/api/v1/provider-keys/openai/models";
    lab.api.put(uri, json!({"show": ["gpt-5.5"]})).await.ok();
    assert!(!lab.catalog().await[0]["hidden"].as_bool().unwrap());
    assert_eq!(with_id(&models(&lab.api).await, "gpt-5.5").len(), 1);
}

/// How OpenAI rejects `param`, by default for an unverified organization.
fn refusal(status: u16, param: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({"error": {
        "message": "Your organization must be verified to generate reasoning summaries.",
        "type": "invalid_request_error", "param": param, "code": "unsupported_value"}}))
}

#[tokio::test]
async fn a_refused_reasoning_summary_is_dropped_until_the_key_is_saved_again() {
    let mut lab = Lab::new("unverified", &["gpt-5.5"]).await;
    let asks = |r: &Request| {
        let body: Value = r.body_json().unwrap();
        body["reasoning"].get("summary").is_some()
    };
    Mock::given(asks)
        .respond_with(refusal(400, "reasoning.summary"))
        .with_priority(1)
        .mount(&lab.provider)
        .await;
    let asked = |dropped: &Value| {
        let mut asked = dropped.clone();
        asked["summary"] = json!("detailed");
        asked
    };
    let mut agent = String::new();
    for (model, effort, dropped) in [
        ("gpt-5.5", Some("off"), json!({"effort": "none"})),
        ("openai_resp::gpt-5.5", None, json!({"effort": "medium"})),
        ("openai_resp::gpt-5.5", Some("off"), json!({})),
        ("gpt-5.5", Some("high"), json!({"effort": "high"})),
    ] {
        lab.discover().await;
        agent = lab.agent(model, effort).await;
        let refused = [asked(&dropped), dropped.clone()];
        assert_eq!(lab.reasoning(&agent).await, refused, "{model}");
        assert_eq!(lab.reasoning(&agent).await, [dropped], "remembered");
    }

    let before = requests(&lab.provider).await.len();
    lab.compact("openai_resp::gpt-5.5").await;
    let compacted = &requests(&lab.provider).await[before..];
    assert_eq!(compacted.len(), 1);
    assert_eq!(Sent::of(&compacted[0]).body["reasoning"], json!({}));

    let dropped = json!({"effort": "high"});
    let refused = [asked(&dropped), dropped.clone()];
    let first_key = std::mem::replace(&mut lab.key, "sk-unverified-too".into());
    assert_eq!(lab.reasoning(&agent).await, refused, "another key is asked");
    lab.key = first_key;
    assert_eq!(lab.reasoning(&agent).await, [dropped], "the first is not");

    let listings = requests(&lab.listing).await.len();
    let save = json!({"provider": "openai", "value": lab.key});
    let saved = lab.api.post("/api/v1/provider-keys", save).await;
    saved.is(StatusCode::NO_CONTENT);
    wait_until("the save rediscovers", WAIT_DEADLINE, || async {
        requests(&lab.listing).await.len() > listings
    })
    .await;
    assert_eq!(lab.reasoning(&agent).await, refused, "a saved key is asked");
}

/// A refusal says nothing about the other models on the same key.
#[tokio::test]
async fn a_refused_summary_is_remembered_for_its_model_alone() {
    let lab = Lab::new("per-model", &["gpt-5.5", "gpt-5.4", "gpt-5.2"]).await;
    lab.discover().await;
    let refuses = |r: &Request| {
        let body: Value = r.body_json().unwrap();
        body["model"] != "gpt-5.2" && body["reasoning"].get("summary").is_some()
    };
    Mock::given(refuses)
        .respond_with(refusal(400, "reasoning.summary"))
        .with_priority(1)
        .mount(&lab.provider)
        .await;
    let accepting = lab.agent("gpt-5.2", Some("high")).await;
    let refusing = [
        lab.agent("gpt-5.5", Some("high")).await,
        lab.agent("gpt-5.4", Some("high")).await,
    ];
    let tried = [
        json!({"effort": "high", "summary": "detailed"}),
        json!({"effort": "high"}),
    ];
    for _ in 0..2 {
        for agent in &refusing {
            assert_eq!(lab.reasoning(agent).await, tried);
        }
        for agent in &refusing {
            assert_eq!(lab.reasoning(agent).await, tried[1..]);
        }
        assert_eq!(lab.reasoning(&accepting).await, tried[..1]);
        // Clears what the key's organization refused, for every model.
        lab.discover().await;
    }
}

/// Nothing is remembered unless dropping the summary made the request work.
#[tokio::test]
async fn other_rejections_fail_the_turn_and_keep_summaries() {
    let lab = Lab::new("rejected", &["gpt-5.5"]).await;
    lab.discover().await;
    let mut ctx = lab.executor("gpt-5.5");
    ctx.reasoning_effort = Arc::new("high".into());
    let agent = agent_row(&lab.state.pool, &lab.agent("gpt-5.5", None).await).await;
    let asked = json!({"effort": "high", "summary": "detailed"});
    let dropped = json!({"effort": "high"});
    for (status, param, tried) in [
        (400, "max_output_tokens", vec![asked.clone()]),
        (422, "reasoning.summary", vec![asked.clone()]),
        (400, "reasoning.summary", vec![asked.clone(), dropped]),
    ] {
        Mock::given(method("POST"))
            .respond_with(refusal(status, param))
            .up_to_n_times(tried.len() as u64)
            .with_priority(1)
            .mount(&lab.provider)
            .await;
        for (expected, fails) in [(tried, true), (vec![asked.clone()], false)] {
            let before = requests(&lab.provider).await.len();
            create_test_message(&lab.state.pool, &agent.id, "go").await;
            let (_interrupt, rx) = tokio::sync::watch::channel(None);
            let turn = ctx.execute(agent.clone(), rx).await;
            assert_eq!(turn.is_err(), fails, "{status} {param}: {turn:?}");
            let sent = &requests(&lab.provider).await[before..];
            let sent = sent.iter().map(|r| Sent::of(r).body["reasoning"].clone());
            assert_eq!(sent.collect::<Vec<_>>(), expected, "{status} {param}");
        }
    }
}

/// The same model on the API key and on the Codex sign-in: signing in or out
/// never moves the bare id to the other account.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_selection_always_bills_the_api_key() {
    let lab = Lab::new("accounts", &["gpt-5.5"]).await;
    lab.discover().await;
    let account = |sent: &Sent| (sent.host.clone(), sent.auth.clone());
    let on_key = ("api.openai.com".to_string(), "Bearer sk-accounts".into());
    let bare = lab.agent("gpt-5.5", None).await;
    let sent = lab.turn_each(std::slice::from_ref(&bare)).await;
    assert_eq!(account(&sent[0]), on_key, "API key only");

    let slugs: &[&str] = &["gpt-5.5"];
    let logins = [
        codex::Login::sign_in("codex-token-1", "refresh-1", slugs),
        codex::Login::refresh("codex-token-2", "refresh-2", Some(slugs)),
    ];
    let mut subscription = None;
    for (n, login) in logins.into_iter().enumerate() {
        login.seed(&lab.state.pool).await;
        // Dropped first: the overlay keeps an entry that already has a key.
        let codex = "openai_resp::gpt-5.5";
        lab.state.models_overrides.write().unwrap().remove(codex);
        codex::publish_custom_models(&lab.state).await;
        lab.discover().await;
        let rows = models(&lab.api).await;
        for (id, source) in [("gpt-5.5", "discovered"), (codex, "custom")] {
            let row = with_id(&rows, id);
            assert_eq!(row.len(), 1, "{id}");
            assert_eq!(row[0]["source"], source, "{id}");
            assert_eq!(row[0]["dispatchable"], true, "{id}");
        }
        if subscription.is_none() {
            subscription = Some(lab.agent(codex, None).await);
        }
        let agents = [bare.clone(), subscription.clone().unwrap()];
        let sent = lab.turn_each(&agents).await;
        assert_eq!(account(&sent[0]), on_key, "sign-in {n}");
        let token = format!("Bearer codex-token-{}", n + 1);
        assert_eq!(account(&sent[1]), ("chatgpt.com".into(), token));
    }

    saturn::api::auth_codex::logout_for_test(&lab.state).await;
    let agent = agent_row(&lab.state.pool, &bare).await;
    assert_eq!(agent.model.as_deref(), Some("gpt-5.5"));
    let sent = lab.turn_each(&[bare]).await;
    assert_eq!(account(&sent[0]), on_key, "signed out");
}
