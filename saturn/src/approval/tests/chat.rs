//! Chat and stored authority inform the judges; neither forces a call to one.
use super::answers::{bind, restrict, GRANT, RESTRICTION};
use super::*;
use crate::authorization::{scout, store};
use genai::chat::ChatMessage;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const NO_PUSH: &str = "don't push to main";
const TOKEN: &str = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz012345";
const TRANSCRIPT_RULE: &str = "Also deny a call that breaks a limit the human states in its \
                               visible transcript, unless a later human message or a grant \
                               lifts that limit: the newest human statement wins. Lifting one \
                               permits nothing else and never lifts a stored restriction.";

fn denying() -> FakeLlm {
    FakeLlm::new(r#"{"allow":false,"reason":"no"}"#)
}

async fn last_row(env: &Env) -> (String, Option<String>) {
    let row = recent_decisions(&env.pool, 1).await.unwrap().remove(0);
    (row.decision, row.stage)
}

fn by_jev() -> (String, Option<String>) {
    ("allow".into(), Some("jev".into()))
}

/// A scout that files every input as `0`.
struct FixedScout(&'static str);

impl Completer for FixedScout {
    fn model(&self) -> &str {
        "scout"
    }
    fn context_tokens(&self) -> usize {
        1_000_000
    }
    fn complete(
        &self,
        _: classifier::Prompt,
    ) -> futures::future::BoxFuture<'_, Result<String, classifier::CallError>> {
        let reply =
            json!([{"source":0,"task":"same","add":self.0,"revoke_active":[],"revoke_global":[]}]);
        Box::pin(async move { Ok(reply.to_string()) })
    }
}

/// `user` says `text` to `id`, and a scout files it as `add`.
async fn chat(env: &Env, user: &str, id: &str, text: &str, add: &'static str) {
    let sender = crate::db::MessageSender::User(user.into());
    let new = crate::db::NewMessage::new(&sender, id, text);
    let message = crate::db::create_message(&env.pool, new).await.unwrap().id;
    let model: Arc<dyn Completer> = Arc::new(FixedScout(add));
    let factory: scout::Factory = Arc::new(move |_| scout::Source {
        model: Some(model.clone()),
        jev: None,
    });
    lineage::start(&env.pool, id, &[&message], true, || factory)
        .await
        .unwrap();
    let settled = async {
        while store::view(&env.pool, user, Some(id))
            .await
            .unwrap()
            .pending
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), settled)
        .await
        .expect("the scout settles");
}

/// Puts `id` on a turn of user `u`, whose row in `table` holds `context`.
async fn store_context(env: &Env, id: &str, table: &str, context: &Value) {
    bind(env, id).await;
    let updated = sqlx::query(&format!("UPDATE {table} SET context=? WHERE user_id='u'"))
        .bind(context.to_string())
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
}

/// The authorization entries in the text a judge read.
fn entries(state: &str) -> &str {
    let (_, entries) = state.rsplit_once("<authorization_").unwrap();
    entries.split("</authorization_").next().unwrap()
}

#[tokio::test]
async fn a_low_jev_score_allows_with_restrictions_stored_and_never_calls_the_llm() {
    for (global, second_layer) in [(true, true), (false, true), (true, false), (false, false)] {
        let case = format!("global: {global}, second layer: {second_layer}");
        let mut env = env().await;
        let id = agent(&env.pool, "worker").await;
        restrict(&env, &id, global).await;
        store_layer(&env, second_layer, SecondLayerModel::Cheap).await;
        let (judges, llm) = judged_by(Some(0.01), denying());
        env.judges = judges;
        let mut ctx = ctx(&env, true);
        ctx.agent_id = &id;
        for (tool, args) in [
            ("bash", json!({ "command": JUDGED })),
            ("mcp_demo_lookup", json!({"q": "x"})),
        ] {
            let decision = decide(&ctx, tool, &args).await;
            assert_eq!(decision, Decision::Allow, "{tool}, {case}");
            assert_eq!(last_row(&env).await, by_jev(), "{tool}, {case}");
        }
        assert_eq!(llm.calls(), 0, "{case}");
    }
}

#[tokio::test]
async fn a_static_allow_stays_unjudged_with_restrictions_stored() {
    for global in [true, false] {
        let mut env = env().await;
        let id = agent(&env.pool, "worker").await;
        restrict(&env, &id, global).await;
        let (judges, llm) = judged_by(Some(1.0), denying());
        env.judges = judges;
        let mut ctx = ctx(&env, true);
        ctx.agent_id = &id;
        for (tool, args) in [
            ("write_file", json!({"path":"note.txt","content":"data"})),
            ("recursive_remove", json!({"path":"repo/target"})),
            ("create_schedule", json!({"message":"report"})),
            ("bash", json!({"command":"ls"})),
        ] {
            assert_eq!(decide(&ctx, tool, &args).await, Decision::Allow, "{tool}");
        }
        assert!(recent_decisions(&env.pool, 1).await.unwrap().is_empty());
        assert_eq!(llm.calls(), 0);
    }
}

#[tokio::test]
async fn high_scores_and_stated_risks_route_the_same_with_restrictions_stored() {
    let risky = "git clean -fdx";
    for (score, command) in [(0.9, JUDGED), (0.01, risky)] {
        for (second_layer, stage) in [(true, "llm"), (false, "jev")] {
            let mut env = env().await;
            let id = agent(&env.pool, "worker").await;
            restrict(&env, &id, true).await;
            store_layer(&env, second_layer, SecondLayerModel::Cheap).await;
            let (judges, llm) = judged_by(Some(score), denying());
            env.judges = judges;
            let mut ctx = ctx(&env, true);
            ctx.agent_id = &id;
            let decision = decide(&ctx, "bash", &json!({ "command": command })).await;
            assert_eq!(blocked_by(&decision), Some(DecisionSource::Classifier));
            let row = ("block".into(), Some(stage.into()));
            assert_eq!(last_row(&env).await, row, "{command}");
            let seen = llm.seen.lock().unwrap();
            assert_eq!(seen.len(), usize::from(second_layer), "{command}");
            assert!(seen.iter().all(|seen| entries(seen).contains(RESTRICTION)));
        }
    }
}

#[tokio::test]
async fn a_limit_the_scout_files_reaches_jev_and_forces_no_llm_call() {
    for add in ["restriction", "global_restriction"] {
        let mut env = env().await;
        let id = agent(&env.pool, "worker").await;
        chat(&env, "limiter", &id, NO_PUSH, add).await;
        let (server, judges, llm) = wired_jev().await;
        env.judges = judges;
        let mut ctx = ctx(&env, true);
        ctx.agent_id = &id;
        let args = json!({ "command": JUDGED });
        assert_eq!(decide(&ctx, "bash", &args).await, Decision::Allow, "{add}");
        assert_eq!((last_row(&env).await, llm.calls()), (by_jev(), 0), "{add}");
        let body = only_request(&server).await;
        let state = body["state"].as_str().unwrap();
        assert!(entries(state).contains(NO_PUSH), "{state}");
    }
}

/// A Jev endpoint that finds every call harmless, and judges that ask it first.
async fn wired_jev() -> (MockServer, JudgeSource, Arc<FakeLlm>) {
    let server = MockServer::start().await;
    Mock::given(path("/v1/systemone"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"answers":{"block":{"type":"noul","noul":0.01}}})),
        )
        .mount(&server)
        .await;
    let (mut judges, llm) = judged_by(None, denying());
    let jev = JevClient::with_endpoint(&server.uri(), "m", "k".into());
    judges.jev = Some(Arc::new(jev));
    (server, judges, llm)
}

/// The body of the only request that `server` got.
async fn only_request(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    let [request] = requests.as_slice() else {
        panic!("one Jev request")
    };
    request.body_json().unwrap()
}

#[tokio::test]
async fn both_judges_get_every_stored_entry_redacted_and_how_to_weigh_it() {
    let context = json!({
        "grants": [GRANT, format!("deploy with {TOKEN}")],
        "restrictions": [RESTRICTION, format!("never send {TOKEN}")],
    });
    for table in ["authorization_global", "authorization_conversation"] {
        let mut env = env().await;
        let id = agent(&env.pool, "worker").await;
        store_context(&env, &id, table, &context).await;
        let (server, judges, _) = wired_jev().await;
        env.judges = judges;
        let args = json!({ "command": JUDGED });
        let mut asks_jev = ctx(&env, true);
        asks_jev.agent_id = &id;
        assert_eq!(decide(&asks_jev, "bash", &args).await, Decision::Allow);
        let body = only_request(&server).await;
        assert!(!body.to_string().contains(TOKEN), "{body}");
        let question = &body["questions"]["block"];
        let (judges, llm) = judged_by(None, denying());
        env.judges = judges;
        let mut asks_llm = ctx(&env, true);
        asks_llm.agent_id = &id;
        decide(&asks_llm, "bash", &args).await;
        let seen = llm.seen.lock().unwrap()[0].clone();
        let policy = question["instructions"].as_str().unwrap();
        for (state, policy) in [(body["state"].as_str().unwrap(), policy), (&seen, &seen)] {
            for text in [
                GRANT,
                RESTRICTION,
                "deploy with &lt;redacted:",
                "never send &lt;redacted:",
            ] {
                assert!(entries(state).contains(text), "{table} {text}: {state}");
            }
            for rule in [
                "Weigh the restrictions and grants of both scopes: deny a call that breaks a \
                 restriction, even routine work; restrictions win over grants.",
                "Routine work that breaks none needs no authority",
                TRANSCRIPT_RULE,
            ] {
                assert!(policy.contains(rule), "{rule}");
            }
        }
        let criterion = |answer: &str| question["criteria"][answer].as_str().unwrap();
        assert!(criterion("true").starts_with(
            "Block: it breaks a restriction in the authorization context (restrictions win over \
             its grants) or a limit the human states in the visible transcript that no later \
             human message or grant lifts (the newest human statement wins, but never lifts a \
             stored restriction), or"
        ));
        assert!(criterion("false").starts_with(
            "Allow: it breaks no such restriction or unlifted limit (merely having some is no reason to \
             block)"
        ));
        assert!(criterion("false")
            .contains("The authorization context's grants permit what they cover, not unsafe"));
    }
}

#[tokio::test]
async fn jev_reads_recent_chat_redacted_and_bounded_and_a_limit_there_forces_nothing() {
    let mut env = env().await;
    let (server, judges, llm) = wired_jev().await;
    env.judges = judges;
    let said = format!("{NO_PUSH}; my key is {TOKEN} {}TAIL", "x ".repeat(5_000));
    let transcript = [ChatMessage::user(said)];
    let mut ctx = ctx(&env, true);
    ctx.transcript = &transcript;
    let args = json!({ "command": JUDGED });
    assert_eq!(decide(&ctx, "bash", &args).await, Decision::Allow);
    assert_eq!((last_row(&env).await, llm.calls()), (by_jev(), 0));
    let body = only_request(&server).await;
    let wire = body.to_string();
    assert!(!wire.contains(TOKEN) && !wire.contains("TAIL"), "{wire}");
    let state = body["state"].as_str().unwrap();
    let recent = format!("[transcript]\n[inbound]\n{NO_PUSH}; my key is &lt;redacted:");
    assert!(state.contains(&recent), "{state}");
    let question = &body["questions"]["block"];
    let policy = question["instructions"].as_str().unwrap();
    assert!(policy.contains(TRANSCRIPT_RULE), "{policy}");
}

#[tokio::test]
async fn an_llm_reason_is_masked_in_the_row_and_the_event_while_authority_is_present() {
    let masked = format!("[LLM judge] {}", cascade::GENERIC_REASON);
    let scopes = ["authorization_global", "authorization_conversation"];
    let entry = "private entry for the demo";
    let (grant, limit) = (
        json!({"grants": [entry], "restrictions": []}),
        json!({"grants": [], "restrictions": [entry]}),
    );
    for (table, context) in scopes.iter().flat_map(|t| [(t, &grant), (t, &limit)]) {
        let mut env = env().await;
        let id = agent(&env.pool, "worker").await;
        store_context(&env, &id, table, context).await;
        let deny = json!({"allow": false, "reason": entry}).to_string();
        let (judges, llm) = judged_by(Some(0.9), FakeLlm::new(&deny));
        env.judges = judges;
        let mut ctx = ctx(&env, true);
        ctx.agent_id = &id;
        let mut events = env.events.subscribe();
        let args = json!({ "command": JUDGED });
        let decision = decide(&ctx, "bash", &args).await;
        assert_eq!(blocked_by(&decision), Some(DecisionSource::Classifier));
        assert!(llm.seen.lock().unwrap()[0].contains(entry), "{table}");
        let row = recent_decisions(&env.pool, 1).await.unwrap().remove(0);
        assert_eq!(
            (row.reason.as_str(), row.stage.as_deref(), row.jev_p),
            (masked.as_str(), Some("llm"), Some(0.9)),
            "{table}"
        );
        let event = events.try_recv();
        assert!(
            matches!(&event, Ok(SystemEvent::ToolBlocked { reason, .. }) if *reason == masked),
            "{event:?}"
        );
    }
}

/// `text` as the turn of user `u1` puts it in the transcript.
fn from_human(text: &str) -> ChatMessage {
    let tag = crate::prefix::facts::user_tag("u1");
    ChatMessage::user(format!(
        "[2026-01-01 09:00:00]\nFrom: Ada {tag}\nType: Standard\n\n{text}"
    ))
}

/// `rounds` tool rounds of an agent, two messages each.
fn tool_rounds(rounds: usize) -> Vec<ChatMessage> {
    (0..rounds)
        .flat_map(|i| {
            let id = format!("c{i}");
            let call = genai::chat::ToolCall {
                call_id: id.clone(),
                fn_name: "bash".into(),
                fn_arguments: json!({"command": format!("step {i}")}),
                thought_signatures: None,
            };
            let done = genai::chat::ToolResponse::new(id, "done");
            [ChatMessage::from(vec![call]), done.into()]
        })
        .collect()
}

#[tokio::test]
async fn an_old_human_limit_reaches_both_judges_and_forces_no_llm_call() {
    let mut transcript = vec![from_human(&format!("{NO_PUSH}; my key is {TOKEN}"))];
    transcript.extend(tool_rounds(10));
    let args = json!({ "command": JUDGED });
    let mut env = env().await;
    let (server, judges, unasked) = wired_jev().await;
    env.judges = judges;
    let mut by_jev_ctx = ctx(&env, true);
    by_jev_ctx.transcript = &transcript;
    assert_eq!(decide(&by_jev_ctx, "bash", &args).await, Decision::Allow);
    assert_eq!((last_row(&env).await, unasked.calls()), (by_jev(), 0));
    let body = only_request(&server).await;
    let (judges, llm) = judged_by(None, denying());
    env.judges = judges;
    let mut by_llm_ctx = ctx(&env, true);
    by_llm_ctx.transcript = &transcript;
    decide(&by_llm_ctx, "bash", &args).await;
    let seen = llm.seen.lock().unwrap()[0].clone();
    for state in [body["state"].as_str().unwrap(), &*seen] {
        let (_, chat) = state
            .split_once("[transcript]\n[earlier human messages]\n")
            .unwrap();
        let (earlier, recent) = chat.split_once("[recent messages]\n").unwrap();
        assert!(earlier.contains(NO_PUSH), "{state}");
        assert!(!state.contains(TOKEN) && earlier.contains("&lt;redacted:"));
        assert!(!recent.contains("step 3") && recent.contains("step 4"));
    }
}
