#![cfg(target_os = "linux")]

mod common;

use common::{
    openai_chat_sse, openai_tool_call, run_turn, test_app_with_config_and_state, test_config,
    test_executor, Api,
};
use saturn::db;
use saturn::tools::{
    agent_ns,
    oneshot::{run_oneshot, OneshotError, OneshotOpts},
    sandbox::SandboxPolicy,
};
use serde_json::{json, Value};
use std::time::Duration;
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

/// Runs this process in the native domain, which can be set only once.
async fn native() {
    static SET: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    SET.get_or_init(|| async {
        let mut config = saturn::Config::default();
        config.selfhost.native = true;
        config.selfhost.operator_token = Some("x".repeat(32));
        agent_ns::initialize_runtime(&config).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn native_shell_refuses_before_any_side_effect_without_sandbox_or_judge() {
    native().await;
    let dir = tempfile::tempdir().unwrap();
    let sandbox = SandboxPolicy::default();
    let options = |command| OneshotOpts {
        command,
        timeout: Duration::from_secs(30),
        working_dir: Some(dir.path()),
        sandbox: &sandbox,
        run_as_user: None,
        agent_ns: None,
        user_path_additions: &[],
        extra_env: &[],
        stdin: None,
    };
    let result = run_oneshot(options("touch started; ./Xvfb -displayfd 1")).await;
    assert!(matches!(result, Err(OneshotError::Setup(_))));
    assert!(!dir.path().join("started").exists());
    let mut watcher = options("./xvfb-run -a true");
    watcher.extra_env = &[("AUTO_DISPLAY", "1")];
    assert!(matches!(
        run_oneshot(watcher).await,
        Err(OneshotError::Setup(_))
    ));
    let docs = run_oneshot(options("echo 'Xvfb -displayfd 1'"))
        .await
        .unwrap();
    assert_eq!(docs.stdout, b"Xvfb -displayfd 1\n");
}

/// Files chat as inert, declines every judged call, and has the agent call
/// `python3 test_demo.py` once.
fn respond(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = request.body_json().unwrap();
    let last = body["messages"].as_array().unwrap().last().unwrap();
    if body["stream"] == true {
        let args = json!({"command": "python3 test_demo.py"});
        let call = openai_tool_call(0, "call-1", "bash", args);
        let reply = match last["role"] == "tool" {
            true => openai_chat_sse("Finished.", &[]),
            false => openai_chat_sse("", &[call]),
        };
        return ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(reply);
    }
    let batch: Option<Value> = serde_json::from_str(last["content"].as_str().unwrap()).ok();
    let content = match batch.as_ref().and_then(|batch| batch["inputs"].as_array()) {
        Some(inputs) => json!(inputs
            .iter()
            .map(
                |input| json!({"source": input["source"], "task": "same", "add": "none",
                "revoke_active": [], "revoke_global": []})
            )
            .collect::<Vec<_>>()),
        None => json!({"allow": false, "reason": "the judge was asked"}),
    };
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "c", "object": "chat.completion", "created": 0, "model": "gpt-4o",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": content.to_string()}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
}

#[tokio::test]
#[ignore = "requires local Docker with the pinned offline image; no workflow runs it"]
async fn an_offline_build_runs_unjudged_whether_or_not_restrictions_are_stored() {
    native().await;
    for restrictions in [json!([]), json!(["read only"])] {
        let (app, state) = test_app_with_config_and_state(test_config()).await;
        let api = Api::login(&app, "builder").await;
        let settings = "/api/v1/settings/authorization";
        let current = api.get(settings).await.ok();
        let edit = json!({"owner": current["owner"], "revision": current["revision"],
            "global": {"grants": [], "restrictions": restrictions}});
        api.put(settings, edit).await.ok();
        let agent = common::create_test_agent(&state.pool, "worker", None).await;
        let (idle, executing) = (db::AgentStatus::Idle, db::AgentStatus::Executing);
        assert!(
            db::transition_agent_status(&state.pool, &agent.id, idle, executing)
                .await
                .unwrap()
        );
        let user = db::MessageSender::User(current["owner"].as_str().unwrap().into());
        let ask = db::NewMessage::new(&user, &agent.id, "Run the demo test");
        db::create_message(&state.pool, ask).await.unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(respond)
            .mount(&server)
            .await;
        let workspace = tempfile::tempdir().unwrap();
        let test =
            "import unittest\n\nclass Demo(unittest.TestCase):\n    def test_sum(self):\n        \
                    self.assertEqual(2 + 2, 4)\n\nunittest.main()\n";
        std::fs::write(workspace.path().join("test_demo.py"), test).unwrap();
        let model = "openai::gpt-4o";
        let mut ctx = test_executor(&state, model, &format!("{}/", server.uri()));
        let mut tiers = (*ctx.resolved_tiers).clone();
        tiers.cheap = model.into();
        tiers.default_model = model.into();
        ctx.resolved_tiers = std::sync::Arc::new(tiers);
        ctx.skills_config.enabled = false;
        ctx.selfhost_native = true;
        ctx.workspace_dir = Some(workspace.path().to_owned());
        run_turn(&ctx, &agent).await;
        let requests = common::llm_requests(&server).await;
        let messages = requests.last().unwrap()["messages"].as_array().unwrap();
        let result = messages.last().unwrap()["content"].as_str().unwrap();
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["exit_code"], 0, "{restrictions}: {result}");
        assert!(
            result["stderr"].as_str().unwrap().contains("Ran 1 test"),
            "{result}"
        );
        assert!(!requests.iter().any(|request| request
            .to_string()
            .contains("python3 test_demo.py")
            && request["stream"] != true));
    }
}
