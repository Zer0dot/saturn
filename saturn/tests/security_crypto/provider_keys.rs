//! BYOK provider keys: stored encrypted under the sentinel `system` user in
//! `user_credentials`; a session-gated API that never echoes or logs a value;
//! the resolver and pre-LLM gate that pick the key slot for a dispatch; and
//! the dispatcher halts that surface a missing key.

use crate::common::{
    agent_row, create_test_agent, drain, scalar, test_app, test_app_with_events,
    test_credential_key, test_pool, Api,
};
use axum::http::{Method, StatusCode};
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::{resolve_byok_auth, Config, ModelConfig, ModelOverride};
use saturn::db::{self, AgentStatus, SYSTEM_USER_ID};
use saturn::dispatcher::{
    halt_agent_on_llm_error, halt_message_for_error, COMPACTION_HALT_MESSAGE,
};
use saturn::events::SystemEvent;
use saturn::executor::{check_provider_key_required, ExecutorError};
use saturn::provider_keys::{ProviderKeys, ProviderName};
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const KEYS: &str = "/api/v1/provider-keys";

/// Distinctive sentinel so leak checks can't coincidentally match log/JSON
/// output — stronger than checking for the literal word "value".
const SENTINEL_SECRET: &str = "sk-ant-ZZ-DO-NOT-LEAK-THIS-PROVIDER-KEY-SENTINEL-7f3e";

async fn stored_rows(pool: &SqlitePool, name: &str) -> i64 {
    let sql = "SELECT COUNT(*) FROM user_credentials WHERE owner_user_id = ? AND name = ?";
    scalar(pool, sql, &[SYSTEM_USER_ID, name]).await
}

#[tokio::test]
async fn system_provider_keys_upsert_in_place_and_delete_once() {
    let pool = test_pool().await;
    let key = test_credential_key();
    // test_pool already seeded once.
    db::ensure_system_user(&pool).await.unwrap();
    db::ensure_system_user(&pool).await.unwrap();
    let sql = "SELECT COUNT(*) FROM users WHERE id = ?";
    assert_eq!(scalar::<i64>(&pool, sql, &[SYSTEM_USER_ID]).await, 1);

    let upsert = |provider, value| db::upsert_system_provider_key(&pool, &key, provider, value);
    upsert(ProviderName::Anthropic, "sk-ant-x").await.unwrap();
    upsert(ProviderName::OpenAI, "sk-oa-y").await.unwrap();
    let keys = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), Some("sk-ant-x"));
    assert_eq!(keys.get(ProviderName::OpenAI), Some("sk-oa-y"));
    assert_eq!(keys.get(ProviderName::Groq), None);

    upsert(ProviderName::Anthropic, "v2").await.unwrap();
    assert_eq!(
        stored_rows(&pool, "anthropic").await,
        1,
        "UPSERT must collapse to a single row per provider"
    );
    let keys = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), Some("v2"));

    upsert(ProviderName::Groq, "k").await.unwrap();
    let delete = || db::delete_system_provider_key(&pool, ProviderName::Groq);
    assert!(delete().await.unwrap());
    assert!(
        !delete().await.unwrap(),
        "second delete must return false (idempotent miss)"
    );
}

#[tokio::test]
async fn get_system_provider_keys_skips_unknown_names() {
    // Forward-compat: a stale DB row with an unrecognized provider name must
    // be skipped with a warn, not panic.
    let pool = test_pool().await;
    let key = test_credential_key();
    sqlx::query(
        "INSERT INTO user_credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind("cred-bogus")
    .bind(SYSTEM_USER_ID)
    .bind("totally_unknown_provider")
    .bind(saturn::credentials::encrypt(&key, "stale-value"))
    .bind(0_i64)
    .execute(&pool)
    .await
    .unwrap();
    let keys = db::get_system_provider_keys(&pool, &key).await.unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), None);
    assert_eq!(keys.get(ProviderName::OpenAI), None);
}

#[tokio::test]
async fn get_encrypted_credential_by_name_does_not_leak_system_rows() {
    // An integration lookup by name (e.g. `anthropic`) must not see the
    // system-owned row's value.
    let pool = test_pool().await;
    let key = test_credential_key();
    db::upsert_system_provider_key(&pool, &key, ProviderName::Anthropic, "sk-system")
        .await
        .unwrap();
    let hit = db::get_encrypted_credential_by_name(&pool, "anthropic")
        .await
        .unwrap();
    assert!(
        hit.is_none(),
        "get_encrypted_credential_by_name must exclude system-owned rows"
    );
}

#[tokio::test]
async fn posted_keys_are_stored_encrypted_and_never_echoed() {
    let (api, pool) = Api::authed().await;
    for (provider, slot, value) in [
        ("anthropic", ProviderName::Anthropic, "sk-ant-secret"),
        ("jev", ProviderName::Jev, "jev-secret-key"),
        ("moonshot", ProviderName::Moonshot, "sk-moonshot-test"),
    ] {
        let body = json!({"provider": provider, "value": value});
        let reply = api.post(KEYS, body).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{provider}");

        let sql = "SELECT encrypted_value FROM user_credentials \
                   WHERE owner_user_id = ? AND name = ?";
        let blob: Vec<u8> = scalar(&pool, sql, &[SYSTEM_USER_ID, provider]).await;
        assert!(!blob.is_empty(), "{provider}");
        assert!(
            !String::from_utf8_lossy(&blob).contains(value),
            "{provider} stored in plaintext"
        );
        let keys = db::get_system_provider_keys(&pool, &test_credential_key())
            .await
            .unwrap();
        assert_eq!(keys.get(slot), Some(value), "{provider}");
        let debug = format!("{keys:?}");
        assert!(
            !debug.contains(value),
            "{provider} leaked into Debug: {debug}"
        );
        let set = format!("{provider}: \"set\"");
        assert!(debug.contains(&set), "{provider} not set in Debug: {debug}");

        for uri in [KEYS, "/api/v1/settings/tool-approval", "/api/v1/models"] {
            let reply = api.get(uri).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri} for {provider}");
            let body = reply.body.to_string();
            assert!(!body.contains(value), "{uri} leaked {provider}: {body}");
            if uri == KEYS {
                assert_eq!(reply.body[provider], true, "{provider}");
                assert_eq!(reply.body["openai"], false, "{provider}");
            }
        }
    }
}

#[tokio::test]
async fn delete_clears_the_row_and_an_unset_slot_is_404() {
    let (api, pool) = Api::authed().await;
    let body = json!({"provider": "openai", "value": "sk-x"});
    api.post(KEYS, body).await.is(StatusCode::NO_CONTENT);
    let reply = api.delete("/api/v1/provider-keys/openai").await;
    reply.is(StatusCode::NO_CONTENT);
    assert_eq!(stored_rows(&pool, "openai").await, 0);
    let reply = api.delete("/api/v1/provider-keys/groq").await;
    reply.is(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn post_rejects_an_unknown_provider_or_a_blank_value() {
    let (api, _pool) = Api::authed().await;
    for (body, why) in [
        (
            json!({"provider": "bogus", "value": "k"}),
            "unknown provider",
        ),
        (
            json!({"provider": "anthropic", "value": "   "}),
            "blank value",
        ),
    ] {
        let reply = api.post(KEYS, body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{why}");
    }
}

#[tokio::test]
async fn endpoints_require_session_cookie() {
    let (app, _pool) = test_app().await;
    let anon = Api::anon(&app);
    for (method, uri) in [
        (Method::POST, KEYS),
        (Method::GET, KEYS),
        (Method::DELETE, "/api/v1/provider-keys/anthropic"),
    ] {
        let body = (method == Method::POST).then(|| json!({"provider": "anthropic", "value": "k"}));
        let reply = anon.call(method, uri, body).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
async fn provider_key_updated_event_fires_on_post_and_delete_and_does_not_leak_sentinel() {
    let (app, _pool, events) = test_app_with_events().await;
    let mut rx = events.subscribe();
    let api = Api::login(&app, "alice").await;

    let body = json!({"provider": "anthropic", "value": SENTINEL_SECRET});
    api.post(KEYS, body).await;
    let mut saw_set = false;
    for event in drain(&mut rx) {
        if let SystemEvent::ProviderKeyUpdated {
            provider,
            kind,
            set_by_user_id,
        } = &event
        {
            assert_eq!(provider, "anthropic");
            assert_eq!(kind, "set");
            assert!(!set_by_user_id.is_empty());
            saw_set = true;
            // A future field carrying the bytes would fail here.
            let json = serde_json::to_string(&event).unwrap();
            assert!(!json.contains(SENTINEL_SECRET), "event leaked: {json}");
        }
    }
    assert!(saw_set, "POST must emit ProviderKeyUpdated{{kind:\"set\"}}");

    api.delete("/api/v1/provider-keys/anthropic").await;
    let saw_removed = drain(&mut rx).iter().any(
        |event| matches!(event, SystemEvent::ProviderKeyUpdated { kind, .. } if kind == "removed"),
    );
    assert!(
        saw_removed,
        "DELETE must emit ProviderKeyUpdated{{kind:\"removed\"}}"
    );
}

#[test]
fn provider_key_updated_event_json_has_exactly_expected_keys() {
    // Any future field (e.g. one named `key`/`secret`) fails this test.
    let event = SystemEvent::ProviderKeyUpdated {
        provider: "anthropic".to_string(),
        kind: "set".to_string(),
        set_by_user_id: "user-1".to_string(),
    };
    let json = serde_json::to_value(&event).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    keys.sort();
    assert_eq!(keys, ["kind", "provider", "set_by_user_id", "type"]);
}

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
    type Writer = SharedBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

static CAPTURE: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

fn capture_buf() -> Arc<Mutex<Vec<u8>>> {
    CAPTURE
        .get_or_init(|| {
            let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
            tracing_subscriber::fmt()
                .with_writer(SharedBuf(buf.clone()))
                .with_max_level(tracing::Level::TRACE)
                .with_target(true)
                .with_ansi(false)
                .try_init()
                .ok();
            buf
        })
        .clone()
}

#[tokio::test]
async fn post_provider_key_does_not_log_value_anywhere() {
    // The POST handler, `upsert_system_provider_key` and the discovery task
    // the POST spawns may log the provider name, never the value.
    let buf = capture_buf();
    let start = buf.lock().unwrap().len();

    let (api, _pool) = Api::authed().await;
    // Only this test posts gemini, so the control line is this POST's.
    let body = json!({"provider": "gemini", "value": SENTINEL_SECRET});
    api.post(KEYS, body).await.is(StatusCode::NO_CONTENT);

    let captured = String::from_utf8_lossy(&buf.lock().unwrap()[start..]).to_string();
    assert!(
        captured.contains("upsert_system_provider_key provider=gemini"),
        "the capture missed this POST, so the leak check would be vacuous"
    );
    assert!(
        !captured.contains(SENTINEL_SECRET),
        "POST /provider-keys leaked the value into tracing output: {captured}"
    );
}

fn keys(slots: &[(ProviderName, &str)]) -> Arc<RwLock<ProviderKeys>> {
    let mut keys = ProviderKeys::empty();
    for (provider, value) in slots {
        keys.set(*provider, value.to_string());
    }
    Arc::new(RwLock::new(keys))
}

fn one_override(model: &str, entry: ModelOverride) -> HashMap<String, ModelOverride> {
    HashMap::from([(model.to_string(), entry)])
}

fn env_override(model: &str, env: &str) -> HashMap<String, ModelOverride> {
    let entry = ModelOverride {
        api_key_env: Some(env.to_string()),
        ..Default::default()
    };
    one_override(model, entry)
}

fn endpoint_override(model: &str, endpoint: &str) -> HashMap<String, ModelOverride> {
    let entry = ModelOverride {
        endpoint: Some(endpoint.to_string()),
        ..Default::default()
    };
    one_override(model, entry)
}

/// Moonshot runs through `AdapterKind::OpenAI` via the `kimi` alias;
/// `byok_provider` tells it apart from real OpenAI.
fn kimi_alias() -> HashMap<String, ModelOverride> {
    let entry = ModelOverride {
        endpoint: Some("https://api.moonshot.ai/v1/".to_string()),
        byok_provider: Some(ProviderName::Moonshot),
        ..Default::default()
    };
    one_override("openai::kimi-k2.6", entry)
}

/// `untouched` (genai's default auth stays), `none`, `key:<v>` or `env:<var>`.
fn auth_label(auth: Option<AuthData>) -> String {
    match auth {
        None => "untouched".into(),
        Some(AuthData::None) => "none".into(),
        Some(AuthData::Key(key)) => format!("key:{key}"),
        Some(AuthData::FromEnv(var)) => format!("env:{var}"),
        Some(other) => format!("{other:?}"),
    }
}

#[test]
fn resolver_picks_the_key_slot_each_dispatch_authenticates_with() {
    use AdapterKind::{Anthropic, OpenAI};
    use ProviderName as P;
    let both = [
        (P::Moonshot, "sk-moonshot-byok"),
        (P::OpenAI, "sk-openai-byok"),
    ];
    for (overrides, slots, model, adapter, expected, why) in [
        (
            HashMap::new(),
            &[(P::Anthropic, "sk-byok-anthropic")][..],
            "claude-sonnet-4-6",
            Anthropic,
            "key:sk-byok-anthropic",
            "a built-in adapter uses its captured key",
        ),
        (
            HashMap::new(),
            &[],
            "claude-sonnet-4-6",
            Anthropic,
            "none",
            "an empty slot is explicit AuthData::None, behind the gate's halt",
        ),
        (
            env_override("openai::kimi-k2.6", "MOONSHOT_API_KEY"),
            &[],
            "openai::kimi-k2.6",
            OpenAI,
            "env:MOONSHOT_API_KEY",
            "[models.X.api_key_env], keyed by genai's `{adapter}::{model}`",
        ),
        (
            one_override("anthropic::claude-haiku-4-5", ModelOverride::default()),
            &[(P::Anthropic, "sk-from-byok")],
            "anthropic::claude-haiku-4-5",
            Anthropic,
            "key:sk-from-byok",
            "a custom model without api_key_env falls through to BYOK",
        ),
        (
            endpoint_override("openai::my-proxy", "https://proxy.example/v1"),
            &[(P::OpenAI, "sk-byok-openai")],
            "openai::my-proxy",
            OpenAI,
            "key:sk-byok-openai",
            "an endpoint-only override still authenticates via BYOK",
        ),
        (
            kimi_alias(),
            &both,
            "openai::kimi-k2.6",
            OpenAI,
            "key:sk-moonshot-byok",
            "the kimi alias uses the Moonshot slot, not OpenAI",
        ),
        (
            kimi_alias(),
            &both,
            "gpt-4o",
            OpenAI,
            "key:sk-openai-byok",
            "real OpenAI never takes the Moonshot key",
        ),
    ] {
        let auth = resolve_byok_auth(&overrides, &keys(slots), model, adapter);
        assert_eq!(auth_label(auth), expected, "{why}");
    }

    // Unmapped adapters keep genai's own env read, or they fail `NoAuthData`.
    let keys = keys(&[(P::Anthropic, "sk-byok-anthropic")]);
    for adapter in [
        AdapterKind::Vertex,
        AdapterKind::Together,
        AdapterKind::Fireworks,
        AdapterKind::Ollama,
        AdapterKind::BigModel,
        AdapterKind::Aliyun,
        AdapterKind::Nebius,
        AdapterKind::Mimo,
        AdapterKind::Zai,
    ] {
        let auth = resolve_byok_auth(&HashMap::new(), &keys, "some-model", adapter);
        assert_eq!(auth_label(auth), "untouched", "{adapter:?}");
    }
}

/// The adapter a missing-key halt names, or `None` when the gate passes.
fn gate(
    model: &str,
    slots: &[(ProviderName, &str)],
    overrides: &HashMap<String, ModelOverride>,
) -> Option<String> {
    match check_provider_key_required(model, &keys(slots), overrides)? {
        ExecutorError::MissingProviderKey { adapter } => Some(adapter),
        other => panic!("{model}: expected MissingProviderKey, got {other:?}"),
    }
}

#[test]
fn pre_llm_gate_halts_exactly_when_the_resolver_would_lack_a_key() {
    use ProviderName as P;
    let none = HashMap::new();
    let moonshot = [(P::Moonshot, "sk-moonshot-byok")];
    for (model, slots, overrides, expected, why) in [
        (
            "claude-sonnet-4-6",
            &[][..],
            &none,
            Some("anthropic"),
            "empty store",
        ),
        (
            "claude-sonnet-4-6",
            &[(P::Anthropic, "k")],
            &none,
            None,
            "key set",
        ),
        (
            "llama-3.1-8b-arbitrary",
            &[],
            &none,
            None,
            "unprefixed names fall through to Ollama, which is not BYOK",
        ),
        (
            "gpt-5-mini",
            &[(P::OpenAI, "sk-oa")],
            &none,
            None,
            "OpenAIResp shares the OpenAI slot",
        ),
        (
            "vertex::claude-sonnet-4-6",
            &[],
            &none,
            None,
            "Vertex uses gcloud ADC",
        ),
        (
            "together::meta-llama/Llama-3-8b-chat-hf",
            &[],
            &none,
            None,
            "Together is configured via api_key_env",
        ),
        (
            "openai::kimi-k2.6",
            &[],
            &env_override("openai::kimi-k2.6", "MOONSHOT_API_KEY"),
            None,
            "a custom api_key_env defers to the env, as the resolver does",
        ),
        (
            "anthropic::claude-haiku-4-5",
            &[],
            &endpoint_override("anthropic::claude-haiku-4-5", "https://proxy.example/v1"),
            Some("anthropic"),
            "an endpoint-only override does not bypass the halt",
        ),
        (
            "openai::kimi-k2.6",
            &[],
            &kimi_alias(),
            Some("moonshot"),
            "the kimi halt names the slot the user must fill",
        ),
        (
            "openai::kimi-k2.6",
            &moonshot,
            &kimi_alias(),
            None,
            "a Moonshot-only deploy dispatches kimi",
        ),
        (
            "gpt-4o",
            &moonshot,
            &kimi_alias(),
            Some("openai"),
            "a Moonshot key cannot stand in for real OpenAI",
        ),
    ] {
        assert_eq!(gate(model, slots, overrides).as_deref(), expected, "{why}");
    }
}

#[test]
fn halt_messages_say_what_happened_and_how_to_recover() {
    use saturn::context::CompactionError;
    let no_truncation = [COMPACTION_HALT_MESSAGE];
    for (error, needles, absent) in [
        (
            ExecutorError::MissingProviderKey {
                adapter: "anthropic".into(),
            },
            &["anthropic", "/settings/provider-keys"][..],
            &[][..],
        ),
        // A refusal streams successfully with no content; idling would hide it.
        (
            ExecutorError::Refusal {
                model: "claude-fable-5".into(),
            },
            &["claude-fable-5", "declined"],
            &[],
        ),
        // Idling would consume the message as if the turn had succeeded.
        (
            ExecutorError::StreamTruncated { attempts: 6 },
            &["6 attempts", "completion event"],
            &[],
        ),
        // Idling would re-run the doomed compaction every poll, billing each.
        (
            ExecutorError::Compaction(CompactionError::NoSummary),
            &["cannot self-recover"],
            &[],
        ),
        (
            ExecutorError::Compaction(CompactionError::HistoryRaceExhausted {
                attempts: 3,
                expected_rows: 10,
                actual_rows: 11,
            }),
            &["retry after concurrent edits settle"],
            // Ordinary retry must not force-truncate race-safe history.
            &no_truncation,
        ),
    ] {
        let label = format!("{error:?}");
        let msg = halt_message_for_error(&error).unwrap_or_else(|| panic!("{label} must halt"));
        for needle in needles {
            assert!(msg.contains(needle), "{label}: {msg}");
        }
        for needle in absent {
            assert!(!msg.contains(needle), "{label}: {msg}");
        }
    }
}

#[test]
fn halt_message_for_non_halting_variants_returns_none() {
    assert!(halt_message_for_error(&ExecutorError::NoMessage).is_none());
    assert!(halt_message_for_error(&ExecutorError::Tool("x".into())).is_none());
    for cause in [
        saturn::interrupt::InterruptCause::PriorityMessage,
        saturn::interrupt::InterruptCause::ModelChanged,
        saturn::interrupt::InterruptCause::OperatorStop,
        saturn::interrupt::InterruptCause::Terminated,
    ] {
        assert!(halt_message_for_error(&ExecutorError::Interrupted { cause }).is_none());
        assert!(
            halt_message_for_error(&ExecutorError::InterruptedDuringCompaction { cause }).is_none()
        );
    }
}

#[test]
fn database_failure_halts_without_exposing_storage_details() {
    for error in [
        sqlx::Error::RowNotFound,
        sqlx::Error::Protocol("synthetic-private-query-and-credential".into()),
    ] {
        let message = halt_message_for_error(&ExecutorError::Database(error))
            .expect("exhausted reads and uncertain writes must halt, not reset through redispatch");
        assert_eq!(
            message,
            "Turn storage operation failed. Safe reads exhausted automatic retries or a write outcome is uncertain; inspect storage before retrying. Unfinished queued messages are retained."
        );
        assert!(!message.contains("synthetic-private-query-and-credential"));
        assert!(!message.contains(COMPACTION_HALT_MESSAGE));
    }
}

#[tokio::test]
async fn a_halt_errors_the_agent_and_emits_agent_errored() {
    // The full chain minus the `ExecutorContext::execute` spawn boundary.
    let missing_key = check_provider_key_required("claude-sonnet-4-6", &keys(&[]), &HashMap::new())
        .expect("gate must fire for an empty store");
    let refusal = ExecutorError::Refusal {
        model: "claude-fable-5".into(),
    };
    for (error, needles) in [
        (
            missing_key,
            &[
                "no provider key set for 'anthropic'",
                "/settings/provider-keys",
            ][..],
        ),
        (refusal, &["declined", "claude-fable-5"]),
    ] {
        let label = format!("{error:?}");
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "Halted", None).await;
        db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Executing)
            .await
            .unwrap();
        let msg = halt_message_for_error(&error).expect("must produce a halt message");
        let (events, mut rx) = tokio::sync::broadcast::channel::<SystemEvent>(16);
        assert!(
            halt_agent_on_llm_error(&pool, &events, &agent.id, &msg).await,
            "{label}: halt must succeed for an Executing agent"
        );

        let row = agent_row(&pool, &agent.id).await;
        assert_eq!(row.status, AgentStatus::Errored, "{label}");
        let stored = row.error_message.unwrap_or_default();
        for needle in needles {
            assert!(stored.contains(needle), "{label}: stored {stored}");
        }
        let mut saw_errored = false;
        for event in drain(&mut rx) {
            if let SystemEvent::AgentErrored { id, error_message } = event {
                assert_eq!(id, agent.id, "{label}");
                for needle in needles {
                    assert!(error_message.contains(needle), "{label}: {error_message}");
                }
                saw_errored = true;
            }
        }
        assert!(saw_errored, "{label}: halt must emit AgentErrored");
    }
}

#[tokio::test]
async fn the_system_user_is_hidden_and_its_name_reserved() {
    let (api, pool) = Api::authed().await;
    for user in api.get("/api/v1/users").await.ok().as_array().unwrap() {
        assert_ne!(
            user["id"], SYSTEM_USER_ID,
            "GET /users lists the system user"
        );
    }
    let anon = Api::anon(&api.app);
    for name in ["system", "System", "SYSTEM", "SyStEm"] {
        let reply = anon
            .post("/api/v1/login", json!({"display_name": name}))
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "login as {name}");
    }
    for name in ["system", "System", "SYSTEM"] {
        assert!(
            db::check_user_name_available(&pool, name).await.is_err(),
            "user {name}"
        );
        assert!(
            db::check_agent_name_available(&pool, name).await.is_err(),
            "agent {name}"
        );
    }
}

#[test]
fn moonshot_slot_parses_summarises_redacts_and_never_takes_openai_dispatch() {
    assert_eq!(ProviderName::Moonshot.as_str(), "moonshot");
    assert_eq!(
        ProviderName::parse("moonshot"),
        Some(ProviderName::Moonshot)
    );
    assert!(ProviderName::all().contains(&ProviderName::Moonshot));
    // A `Moonshot` arm here would steal the key on every real-OpenAI request.
    for adapter in [AdapterKind::OpenAI, AdapterKind::OpenAIResp] {
        assert_eq!(
            ProviderName::from_adapter_kind(adapter),
            Some(ProviderName::OpenAI),
            "{adapter:?}"
        );
    }

    let summary = ProviderKeys::empty().status_summary();
    assert_eq!(summary.get("moonshot"), Some(&false));
    assert_eq!(summary.len(), ProviderName::all().len());
    let mut keys = ProviderKeys::empty();
    keys.set(ProviderName::Moonshot, "sk-moonshot-do-not-leak".into());
    let debug = format!("{keys:?}");
    assert!(!debug.contains("sk-moonshot-do-not-leak"), "{debug}");
    assert!(debug.contains("moonshot: \"set\""), "{debug}");
}

fn model(api_key_env: Option<&str>, byok_provider: Option<ProviderName>) -> ModelConfig {
    ModelConfig {
        adapter: "openai".to_string(),
        model_name: "kimi-k2.6".to_string(),
        endpoint: None,
        api_key_env: api_key_env.map(str::to_string),
        byok_provider,
    }
}

#[test]
fn validate_model_config_allows_api_key_env_or_byok_provider_not_both() {
    let both = model(Some("MOONSHOT_API_KEY"), Some(ProviderName::Moonshot));
    let err = saturn::config::validate_model_config("foo", &both)
        .expect_err("mutual-exclusion check must fail when both fields set");
    assert!(err.contains("api_key_env"));
    assert!(err.contains("byok_provider"));
    assert!(err.contains("[models.foo]"));

    let env_only = model(Some("MOONSHOT_API_KEY"), None);
    saturn::config::validate_model_config("env_only", &env_only).expect("env-only valid");
    let byok_only = model(None, Some(ProviderName::Moonshot));
    saturn::config::validate_model_config("byok_only", &byok_only).expect("byok-only valid");
}

#[test]
fn builtin_kimi_ids_resolve_to_moonshot_endpoint_and_models() {
    let cfg = Config::default();
    let merged = cfg.merged_models();
    for (id, genai_name) in [
        ("kimi-k2.6", "openai::kimi-k2.6"),
        ("kimi-k3", "openai::kimi-k3"),
    ] {
        assert_eq!(cfg.resolve_model(id), genai_name, "{id}");
        let mc = merged.get(id).expect("kimi id must be in merged map");
        assert_eq!(mc.adapter, "openai");
        assert_eq!(mc.model_name, id);
        assert_eq!(
            mc.endpoint.as_deref(),
            Some("https://api.moonshot.ai/v1/"),
            "built-in {id} must point at the Moonshot endpoint"
        );
        assert_eq!(mc.byok_provider, Some(ProviderName::Moonshot));
        assert!(mc.api_key_env.is_none());
    }
}

#[test]
fn user_kimi_alias_overrides_builtin() {
    // e.g. pinning a newer Moonshot version or a private deployment.
    let mut cfg = Config::default();
    let kimi = ModelConfig {
        model_name: "kimi-k2.7-preview".to_string(),
        endpoint: Some("https://moonshot.internal/v1".to_string()),
        ..model(None, Some(ProviderName::Moonshot))
    };
    cfg.models.insert("kimi".to_string(), kimi);
    assert_eq!(
        cfg.resolve_model("kimi"),
        "openai::kimi-k2.7-preview",
        "operator [models.kimi] must win over the built-in"
    );
    let merged = cfg.merged_models();
    let endpoint = merged.get("kimi").unwrap().endpoint.as_deref();
    assert_eq!(endpoint, Some("https://moonshot.internal/v1"));
}
