//! Conversations on one canvas, run turn by turn against the mock provider.

use super::provider::{answer, Desk, Reply};
use super::{drifts, is_thinking, omit_reasoning_items, Canon, Drift, Seen, Wire};
use crate::common::{
    agent_row, create_test_message, scalar, test_app_with_config_and_state, test_config,
    test_executor, wait_until, Api, Tap, WAIT_DEADLINE,
};
use axum::http::StatusCode;
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use saturn::api::AppState;
use saturn::codex_oauth::BASE_URL as CODEX;
use saturn::config::{Config, ModelOverride, ModelOverridesMap};
use saturn::context::calibration::{reading_agent, TokenRatio};
use saturn::db::{self, Agent};
use saturn::executor::{ExecutorContext, ExecutorError};
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Sends every provider call to `uri`, keeping OpenAI's official endpoint in
/// the target so its explicit cache breakpoints stay on the wire. A model of a
/// ChatGPT sign-in gets none, but headers, which such a target would drop.
fn client(uri: &str, overrides: Arc<RwLock<ModelOverridesMap>>) -> genai::Client {
    let uri = uri.to_string();
    let resolver =
        ServiceTargetResolver::from_resolver_fn(move |mut target: genai::ServiceTarget| {
            let overrides = overrides.read().unwrap();
            let entry = overrides.get(&*target.model.model_name);
            let signed_in = entry.is_some_and(|it| it.account_id.is_some());
            let path = match target.model.adapter_kind {
                AdapterKind::OpenAI => "chat/completions",
                AdapterKind::OpenAIResp if !signed_in => "responses",
                _ => {
                    target.endpoint = Endpoint::from_owned(format!("{uri}/"));
                    target.auth = AuthData::from_single("test-key");
                    return Ok(target);
                }
            };
            target.auth = AuthData::RequestOverride {
                url: format!("{uri}/{path}"),
                headers: genai::Headers::from(("content-type", "application/json")),
            };
            Ok(target)
        });
    let client = genai::Client::builder().with_service_target_resolver(resolver);
    client.build().unwrap()
}

/// Caches the dispatcher keeps for as long as its process lives.
struct Process {
    scouts: saturn::skills::scout::ScoutTracker,
    workspace: saturn::config::WorkspaceConfig,
}

impl Process {
    fn new(config: &Config) -> Self {
        Self {
            scouts: saturn::skills::scout::new_tracker(),
            workspace: saturn::config::WorkspaceConfig {
                shells: Default::default(),
                ..config.workspace.clone()
            },
        }
    }
}

/// Lets every shell command outlive its call at once.
pub fn quick_shells(config: &mut Config) {
    config.tools.bash.yield_ms = 1;
    config.tools.bash.rtk.enabled = false;
}

type Tune = Box<dyn Fn(&mut ExecutorContext) + Send + Sync>;

/// One canvas with its mock provider. Turns run one at a time.
pub struct World {
    pub api: Api,
    pub state: AppState,
    pub dir: tempfile::TempDir,
    uri: String,
    desk: Arc<Mutex<Desk>>,
    process: Mutex<Process>,
    tunes: Mutex<Vec<Tune>>,
}

impl World {
    pub async fn new(wire: Wire) -> Arc<Self> {
        Self::with(wire, |_| {}).await
    }

    pub async fn with(wire: Wire, configure: impl FnOnce(&mut Config)) -> Arc<Self> {
        super::alarms::listen();
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config();
        for (field, name) in [
            (&mut config.uploads.dir, "uploads"),
            (&mut config.skills.dir, "skills"),
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            *field = path.display().to_string();
        }
        configure(&mut config);
        let (app, state) = test_app_with_config_and_state(config).await;
        for provider in [
            ProviderName::Anthropic,
            ProviderName::OpenAI,
            ProviderName::Gemini,
            ProviderName::DeepSeek,
            ProviderName::Moonshot,
        ] {
            let mut keys = state.provider_keys.write().unwrap();
            keys.set(provider, "test-key".into());
        }
        if wire == Wire::Codex {
            let sign_in = ModelOverride {
                endpoint: Some(CODEX.into()),
                resolved_key: Some("token-1".into()),
                account_id: Some("acct-1".into()),
                ..Default::default()
            };
            let mut overrides = state.models_overrides.write().unwrap();
            overrides.insert(wire.model().into(), sign_in);
        }
        let desk = Arc::new(Mutex::new(Desk {
            wire,
            agent: String::new(),
            events: state.events.subscribe(),
            script: VecDeque::new(),
            seen: Vec::new(),
            new_prompt: false,
            moved: false,
            demands_reasoning: false,
            compacting: false,
            summaries: Vec::new(),
            sessions: Vec::new(),
            judging: None,
            calls: 0,
        }));
        let provider = axum::Router::new()
            .fallback(answer)
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(desk.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        Arc::new(Self {
            api: Api::login(&app, "operator").await,
            process: Mutex::new(Process::new(&state.config)),
            state,
            dir,
            uri,
            desk,
            tunes: Mutex::default(),
        })
    }

    /// A new conversation titled `title`.
    pub async fn agent(self: &Arc<Self>, title: &str) -> Talk {
        let agent = db::create_agent(&self.state.pool, db::NewAgent::new(title));
        Talk {
            id: agent.await.unwrap().id,
            world: self.clone(),
            seen: Vec::new(),
            judged: 0,
            broken: false,
        }
    }

    /// Changes every later turn's context, on top of earlier tunes.
    pub fn tune(&self, tune: impl Fn(&mut ExecutorContext) + Send + Sync + 'static) {
        self.tunes.lock().unwrap().push(Box::new(tune));
    }

    /// Gives every agent a private workspace, which also brings the GitHub
    /// section and a tool of its own.
    pub fn private_workspaces(&self) {
        let root = self.dir.path().to_path_buf();
        self.tune(move |ctx| {
            ctx.workspace_dir = Some(root.clone());
            ctx.shared_dir = Some(root.clone());
        });
    }

    /// Drops everything the runtime keeps only in memory, except the archive
    /// and token-ratio statics.
    pub fn restart(&self) {
        *self.process.lock().unwrap() = Process::new(&self.state.config);
    }

    /// Later turns use `wire`'s model.
    pub fn switch(&self, wire: Wire) {
        self.desk.lock().unwrap().wire = wire;
    }

    /// Sends a hand-built request to the provider, answered by `reply`.
    pub async fn exchange(&self, body: Value, reply: Reply) -> (StatusCode, String) {
        let (response, _) = {
            let mut desk = self.desk.lock().unwrap();
            desk.script.push_back(reply);
            desk.receive(body)
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        self.desk.lock().unwrap().script.clear();
        (status, String::from_utf8(body.unwrap().into()).unwrap())
    }

    /// The assistant message that answers the newest hand-built request.
    pub fn reply(&self) -> Option<Value> {
        self.desk.lock().unwrap().seen.last()?.reply.last().cloned()
    }

    /// Takes the requests recorded outside any turn.
    pub fn recorded(&self) -> Vec<Seen> {
        std::mem::take(&mut self.desk.lock().unwrap().seen)
    }

    /// The next request may carry a new prompt and tool list, but must still
    /// extend the messages.
    pub fn allow_new_prompt(&self) {
        self.desk.lock().unwrap().new_prompt = true;
    }

    /// Serves the model from `endpoint`, or its own again. The next request may
    /// lose or regain private reasoning, but must keep all else.
    pub fn move_to(&self, endpoint: Option<String>) {
        let mut desk = self.desk.lock().unwrap();
        desk.moved = true;
        let own = (desk.wire == Wire::Codex).then(|| CODEX.to_string());
        self.route(desk.wire, |entry| entry.endpoint = endpoint.or(own));
    }

    /// Signs in to ChatGPT with `token` of `account`. The next request may
    /// differ as after [`Self::move_to`].
    pub fn sign_in(&self, account: &str, token: &str) {
        self.desk.lock().unwrap().moved = true;
        self.route(Wire::Codex, |entry| {
            entry.account_id = Some(account.into());
            entry.resolved_key = Some(token.into());
        });
    }

    /// Gives the operator, who sends each [`Talk::user_turn`], another name.
    pub fn rename_user(&self, name: &str) -> impl Future<Output = ()> + Send + 'static {
        let (api, body) = (self.api.clone(), json!({ "display_name": name }));
        async move {
            api.put("/api/v1/me/display-name", body).await.ok();
        }
    }

    /// Edits where requests for `wire`'s model go, and with which credential.
    pub fn route(&self, wire: Wire, edit: impl FnOnce(&mut ModelOverride)) {
        let mut overrides = self.state.models_overrides.write().unwrap();
        edit(overrides.entry(wire.model().into()).or_default());
    }

    /// The `session-id` of each request since the last call.
    pub fn sessions(&self) -> Vec<Option<String>> {
        std::mem::take(&mut self.desk.lock().unwrap().sessions)
    }

    /// From now on DeepSeek and Moonshot refuse a tool call without reasoning.
    pub fn demand_reasoning(&self) {
        let mut desk = self.desk.lock().unwrap();
        desk.demands_reasoning = matches!(desk.wire, Wire::DeepSeek | Wire::Moonshot);
    }

    /// The next turn has to compact, once; a compaction not announced this way
    /// is a drift.
    pub fn expect_compaction(&self) {
        self.desk.lock().unwrap().compacting = true;
    }

    /// The next approval judge allows its call once `work` is done.
    pub fn allow_after(&self, work: impl Future<Output = ()> + Send + 'static) {
        self.desk.lock().unwrap().judging = Some(Box::pin(work));
    }

    /// The newest request for a compaction summary.
    pub fn summarized(&self) -> String {
        let summaries = &self.desk.lock().unwrap().summaries;
        summaries.last().expect("no summary yet").clone()
    }

    /// The context the dispatcher would build for `agent`'s next turn.
    pub fn context(&self, agent: &Agent) -> ExecutorContext {
        let model = self.desk.lock().unwrap().wire.model();
        let process = self.process.lock().unwrap();
        let mut ctx = ExecutorContext {
            client: client(&self.uri, self.state.models_overrides.clone()),
            reasoning_effort: Arc::new("high".into()),
            workspace_config: process.workspace.clone(),
            scout_tracker: process.scouts.clone(),
            token_ratio: TokenRatio::for_agent(reading_agent(agent), model),
            ..test_executor(&self.state, model, &self.uri)
        };
        for tune in self.tunes.lock().unwrap().iter() {
            tune(&mut ctx);
        }
        ctx
    }
}

/// One agent's conversation and every request it made.
pub struct Talk {
    pub world: Arc<World>,
    pub id: String,
    pub seen: Vec<Seen>,
    /// How many of `seen` were judged already, here or in the agent this one
    /// continues, and whether any of those broke the rule.
    pub judged: usize,
    pub broken: bool,
}

impl Talk {
    /// Queues `message` and runs the turn that answers it with `replies`.
    pub async fn turn(&mut self, message: &str, replies: Vec<Reply>) {
        create_test_message(&self.world.state.pool, &self.id, message).await;
        self.resume(replies).await.expect("turn failed");
    }

    /// [`Self::turn`] for a `message` that the operator sends.
    pub async fn user_turn(&mut self, message: &str, replies: Vec<Reply>) {
        self.post("inbox", json!({ "payload": message })).await;
        self.resume(replies).await.expect("turn failed");
    }

    /// Runs one turn over what is already queued, as the dispatcher does: the
    /// agent is `executing` meanwhile, and a failure is noted and halts it.
    pub async fn resume(&mut self, replies: Vec<Reply>) -> Result<(), ExecutorError> {
        let AppState {
            pool,
            events,
            interrupt_map,
            config,
            ..
        } = &self.world.state;
        let agent = agent_row(pool, &self.id).await;
        let ctx = self.world.context(&agent);
        {
            let mut desk = self.world.desk.lock().unwrap();
            desk.script = replies.into();
            desk.agent = self.id.clone();
        }
        let turn = saturn::dispatcher::claim_dispatch_turn(pool, interrupt_map, &self.id);
        let (claim, interrupts) = turn.await.unwrap().expect("a queued message");
        let turn = ctx.execute_claimed(agent.clone(), interrupts, claim);
        let result = tokio::time::timeout(Duration::from_secs(60), turn)
            .await
            .expect("turn timed out");
        if let Err(error) = &result {
            saturn::dispatcher::finalize_terminal_outcome_with_binding(
                pool,
                events,
                &config.workspace,
                interrupt_map,
                &self.id,
                agent.model.as_deref(),
                agent.model_tier.as_deref(),
                agent.ephemeral_parent_id.is_some(),
                error,
            )
            .await;
        }
        interrupt_map.lock().unwrap().remove(&self.id);
        db::transition_turn_end_to_idle(pool, &self.id)
            .await
            .unwrap();
        let mut desk = self.world.desk.lock().unwrap();
        assert!(desk.script.is_empty(), "unused replies: {result:?}");
        assert!(!desk.compacting, "the turn did not compact");
        self.seen.append(&mut desk.seen);
        result
    }

    /// Posts to an action of this agent; returns the answer.
    pub async fn post(&self, action: &str, body: Value) -> Value {
        let uri = format!("/api/v1/agents/{}/{action}", self.id);
        let reply = self.world.api.post(&uri, body).await;
        assert!(reply.status.is_success(), "{uri}: {}", reply.text);
        reply.body
    }

    /// Interrupts the running turn with the priority message `urgent-news`; its
    /// answer then waits for good.
    pub fn barge_in(&self) -> impl Future<Output = ()> + Send + 'static {
        let uri = format!("/api/v1/agents/{}/priority", self.id);
        let api = self.world.api.clone();
        async move {
            // The interrupt cancels this answer, but must not cancel the post.
            tokio::spawn(async move { api.post(&uri, json!({"payload":"urgent-news"})).await });
            std::future::pending().await
        }
    }

    /// [`Self::barge_in`], but only once the runtime has read all of `said` from
    /// the running answer. It shows no text before it has 80 bytes.
    pub fn barge_in_after(&self, said: &str) -> impl Future<Output = ()> + Send + 'static {
        assert!(said.len() >= 80, "too short to be seen: {said}");
        let mut tap = Tap::new(&self.world.state.events, &[&self.id]);
        let (said, barge_in) = (said.to_string(), self.barge_in());
        async move {
            let mut read = String::new();
            while read != said {
                let event = tap.next().await;
                if event["type"] == "agent_stream_chunk" {
                    read += event["content"].as_str().unwrap();
                }
            }
            barge_in.await
        }
    }

    /// Answers the message of [`Self::barge_in`] with `reply`.
    pub async fn answer_barge_in(&mut self, reply: Reply) {
        let sql = "SELECT COUNT(*) FROM messages WHERE to_agent = ? AND processed = 0";
        wait_until("the priority message", WAIT_DEADLINE, || async {
            scalar::<i64>(&self.world.state.pool, sql, &[&self.id]).await == 1
        })
        .await;
        self.resume(vec![reply]).await.unwrap();
    }

    /// Clears the error that halted the agent, as the operator's retry does.
    pub async fn retry(&self) {
        self.post("retry", json!({})).await;
    }

    /// The conversation of a fork or copy, which must continue this one.
    pub fn continued_by(&self, id: &str) -> Talk {
        Talk {
            world: self.world.clone(),
            id: id.to_string(),
            seen: self.seen.clone(),
            judged: self.judged,
            broken: self.broken,
        }
    }

    /// The same conversation as an Ask sees it: private reasoning removed.
    pub fn without_reasoning(&self) -> Talk {
        let mut talk = self.continued_by(&self.id);
        for seen in &mut talk.seen {
            let rows = match seen.wire {
                wire if wire.is_responses() => seen.body["input"].as_array_mut(),
                _ => seen.body["messages"].as_array_mut(),
            };
            let rows = rows.unwrap();
            omit_reasoning_items(rows);
            omit_reasoning_items(&mut seen.reply);
            for blocks in rows
                .iter_mut()
                .chain(&mut seen.reply)
                .filter_map(|row| row.get_mut("content")?.as_array_mut())
            {
                blocks.retain(|block| !is_thinking(block));
            }
        }
        talk
    }

    /// Every break of the append-only rule that was not judged yet.
    pub fn drifts(&self) -> Vec<Drift> {
        let mut found = drifts(&self.seen);
        found.retain(|drift| drift.at.0 >= self.judged);
        found
    }

    /// How often the runtime itself told of a drift since the last call.
    pub fn alarms(&self) -> usize {
        super::alarms::take(&self.id)
    }

    pub fn last(&self) -> &Seen {
        self.seen.last().expect("no request yet")
    }

    /// The newest request as comparable units.
    pub fn canon(&self) -> Canon {
        Canon::of(self.last().wire, &self.last().body)
    }
}
