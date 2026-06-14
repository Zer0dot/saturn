//! BYOK provider-key behavioral tests. Locks the spec laid out in
//! `(private notes)`:
//!
//! - DB round-trip via the sentinel `system` user owning rows in the
//!   existing `credentials` table.
//! - API surface (POST/GET/DELETE) is session-gated, never echoes the
//!   value, never logs the value.
//! - Resolver hands captured-key bytes to genai via `AuthData::from_single`.
//! - Pre-LLM gate flips agent to `Errored` with the actionable message
//!   when the resolved adapter has no key set.
//! - Custom `[models.X.api_key_env]` path stays untouched (regression).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use saturn::config::resolve_byok_auth;
use saturn::db::{self, AgentStatus, SYSTEM_USER_ID};
use saturn::dispatcher::{halt_agent_on_llm_error, halt_message_for_error};
use saturn::events::SystemEvent;
use saturn::executor::{check_provider_key_required, ExecutorError};
use saturn::provider_keys::{ProviderKeys, ProviderName};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tokio::sync::broadcast;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// DB layer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ensure_system_user_is_idempotent() {
    let pool = crate::common::test_pool().await;
    // test_pool already seeded once; call again to lock the contract.
    db::ensure_system_user(&pool).await.unwrap();
    db::ensure_system_user(&pool).await.unwrap();
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE id = ?")
        .bind(SYSTEM_USER_ID)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.0, 1);
}

#[tokio::test]
async fn upsert_and_get_round_trip() {
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Anthropic, "sk-ant-x")
        .await
        .unwrap();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::OpenAI, "sk-oa-y")
        .await
        .unwrap();
    let keys = db::get_system_provider_keys(&pool, &credential_key)
        .await
        .unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), Some("sk-ant-x"));
    assert_eq!(keys.get(ProviderName::OpenAI), Some("sk-oa-y"));
    assert_eq!(keys.get(ProviderName::Groq), None);
}

#[tokio::test]
async fn upsert_replaces_existing_row_for_same_provider() {
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Anthropic, "v1")
        .await
        .unwrap();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Anthropic, "v2")
        .await
        .unwrap();
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM credentials WHERE owner_user_id = ? AND name = ?")
            .bind(SYSTEM_USER_ID)
            .bind("anthropic")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        row.0, 1,
        "UPSERT must collapse to a single row per provider"
    );
    let keys = db::get_system_provider_keys(&pool, &credential_key)
        .await
        .unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), Some("v2"));
}

#[tokio::test]
async fn delete_removes_row() {
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Groq, "k")
        .await
        .unwrap();
    let removed = db::delete_system_provider_key(&pool, ProviderName::Groq)
        .await
        .unwrap();
    assert!(removed);
    let removed_again = db::delete_system_provider_key(&pool, ProviderName::Groq)
        .await
        .unwrap();
    assert!(
        !removed_again,
        "second delete must return false (idempotent miss)"
    );
}

#[tokio::test]
async fn get_system_provider_keys_skips_unknown_names() {
    // Forward-compat: if a stale DB row carries a name we don't recognize
    // (older build added a provider, was rolled back), the loader must
    // skip with a warn and continue, NOT panic.
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    let blob = saturn::credentials::encrypt(&credential_key, "stale-value");
    sqlx::query(
        "INSERT INTO credentials (id, owner_user_id, name, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind("cred-bogus")
    .bind(SYSTEM_USER_ID)
    .bind("totally_unknown_provider")
    .bind(blob)
    .bind(0_i64)
    .execute(&pool)
    .await
    .unwrap();
    let keys = db::get_system_provider_keys(&pool, &credential_key)
        .await
        .unwrap();
    assert_eq!(keys.get(ProviderName::Anthropic), None);
    assert_eq!(keys.get(ProviderName::OpenAI), None);
}

#[tokio::test]
async fn get_encrypted_credential_by_name_does_not_leak_system_rows() {
    // The cross-namespace guard: an integration credential lookup name
    // (`anthropic`, picked by an agent through a poorly-named catalog
    // entry) MUST NOT pick up the system row's value.
    let pool = crate::common::test_pool().await;
    let credential_key = crate::common::test_credential_key();
    db::upsert_system_provider_key(&pool, &credential_key, ProviderName::Anthropic, "sk-system")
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

// ---------------------------------------------------------------------------
// API surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_provider_key_stores_encrypted_and_updates_summary() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"provider":"anthropic","value":"sk-ant-secret"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // DB row exists, ciphertext != plaintext.
    let (blob,): (Vec<u8>,) = sqlx::query_as(
        "SELECT encrypted_value FROM credentials WHERE owner_user_id = ? AND name = ?",
    )
    .bind(SYSTEM_USER_ID)
    .bind("anthropic")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!blob.is_empty());
    assert_ne!(blob, b"sk-ant-secret".to_vec());

    // GET summary reports it set.
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    assert_eq!(body["anthropic"], serde_json::json!(true));
    assert_eq!(body["openai"], serde_json::json!(false));
    // GET response must NEVER include the value.
    let body_str = body.to_string();
    assert!(
        !body_str.contains("sk-ant-secret"),
        "GET response leaked the value: {}",
        body_str
    );
}

#[tokio::test]
async fn delete_provider_key_clears_db_and_returns_204() {
    let (app, pool, cookie) = crate::common::test_app_authed().await;
    // Seed via POST so we exercise the full path.
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"provider":"openai","value":"sk-x"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/v1/provider-keys/openai")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM credentials WHERE owner_user_id = ? AND name = ?")
            .bind(SYSTEM_USER_ID)
            .bind("openai")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count.0, 0);
}

#[tokio::test]
async fn delete_unknown_provider_returns_404() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/v1/provider-keys/groq")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn post_rejects_invalid_provider_name() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"provider":"bogus","value":"k"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_rejects_empty_value() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"provider":"anthropic","value":"   "}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn endpoints_require_session_cookie() {
    let (app, _pool) = crate::common::test_app().await;
    for (method, uri) in [
        (Method::POST, "/api/v1/provider-keys"),
        (Method::GET, "/api/v1/provider-keys"),
        (Method::DELETE, "/api/v1/provider-keys/anthropic"),
    ] {
        let body = if method == Method::POST {
            Body::from(r#"{"provider":"anthropic","value":"k"}"#)
        } else {
            Body::empty()
        };
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{} {}", uri, "");
    }
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

/// Use a value distinctive enough that it can't appear coincidentally in
/// log output or JSON serialization. Audit-pass-1 stronger version of the
/// "no leak" assertions — the previous tests checked the literal word
/// `"value"` only, which would let a future field carrying the bytes pass.
const SENTINEL_SECRET: &str = "sk-ant-ZZ-DO-NOT-LEAK-THIS-PROVIDER-KEY-SENTINEL-7f3e";

#[tokio::test]
async fn provider_key_updated_event_fires_on_post_and_delete_and_does_not_leak_sentinel() {
    let (app, _pool, events_tx) = crate::common::test_app_with_events().await;
    let mut rx = events_tx.subscribe();
    let cookie = crate::common::make_test_cookie(&app, "alice")
        .await
        .unwrap();

    // POST with a sentinel value — the broadcast event MUST NOT contain
    // it when serialized.
    let body = format!(
        r#"{{"provider":"anthropic","value":"{}"}}"#,
        SENTINEL_SECRET
    );
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let mut saw_set = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::ProviderKeyUpdated {
            ref provider,
            ref kind,
            ref set_by_user_id,
        } = event
        {
            assert_eq!(provider, "anthropic");
            assert_eq!(kind, "set");
            assert!(!set_by_user_id.is_empty());
            saw_set = true;
            // Serialize the captured event and assert the sentinel is
            // absent — locks the wire shape so a future field carrying
            // the bytes would fail this test.
            let json = serde_json::to_string(&event).unwrap();
            assert!(
                !json.contains(SENTINEL_SECRET),
                "captured ProviderKeyUpdated event leaked the sentinel value: {}",
                json
            );
        }
    }
    assert!(saw_set, "POST must emit ProviderKeyUpdated{{kind:\"set\"}}");

    // DELETE → expect kind: "removed"
    let _ = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/v1/provider-keys/anthropic")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut saw_removed = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::ProviderKeyUpdated { kind, .. } = event {
            if kind == "removed" {
                saw_removed = true;
            }
        }
    }
    assert!(
        saw_removed,
        "DELETE must emit ProviderKeyUpdated{{kind:\"removed\"}}"
    );
}

#[tokio::test]
async fn provider_key_updated_event_json_has_exactly_expected_keys() {
    // Stronger structural assertion than "the literal word `value` is
    // absent": parse the serialized JSON, list its keys, and lock the set
    // to exactly {type, provider, kind, set_by_user_id}. Any future field
    // added to the variant would fail this test — catching the
    // "what if a field named `key`/`secret` carrying the bytes lands"
    // failure mode the audit flagged.
    let event = SystemEvent::ProviderKeyUpdated {
        provider: "anthropic".to_string(),
        kind: "set".to_string(),
        set_by_user_id: "user-1".to_string(),
    };
    let json = serde_json::to_string(&event).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let obj = parsed
        .as_object()
        .expect("event serializes to a JSON object");
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.sort();
    let mut expected = vec![
        "kind".to_string(),
        "provider".to_string(),
        "set_by_user_id".to_string(),
        "type".to_string(),
    ];
    expected.sort();
    let actual: Vec<String> = keys.into_iter().cloned().collect();
    assert_eq!(
        actual, expected,
        "ProviderKeyUpdated JSON keys must be exactly {{type,provider,kind,set_by_user_id}}; got {:?}",
        actual
    );
}

// ---------------------------------------------------------------------------
// Tracing buffer audit: POST must not log the captured value anywhere.
// ---------------------------------------------------------------------------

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
            let writer = SharedBuf(buf.clone());
            tracing_subscriber::fmt()
                .with_writer(writer)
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
    // Pin the load-bearing invariant claimed by the handler doc-comment in
    // `src/api/provider_keys.rs`: the POST handler does not log the request
    // body or the `value` field, and the DB op (`upsert_system_provider_key`)
    // only logs the provider name. Install a TRACE-level subscriber that
    // writes to a shared buffer, drive a POST with a sentinel value, and
    // assert the sentinel is absent from the captured output.
    let buf = capture_buf();
    let start = buf.lock().unwrap().len();

    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body = format!(
        r#"{{"provider":"anthropic","value":"{}"}}"#,
        SENTINEL_SECRET
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("Cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Snapshot the window of log output added by this test.
    let end = buf.lock().unwrap().len();
    let captured = String::from_utf8_lossy(&buf.lock().unwrap()[start..end]).to_string();
    assert!(
        !captured.contains(SENTINEL_SECRET),
        "POST /provider-keys leaked the value into tracing output (window {} bytes): {}",
        end - start,
        captured
    );
}

// ---------------------------------------------------------------------------
// Resolver auth resolution (extracted helper)
// ---------------------------------------------------------------------------
//
// `resolve_byok_auth` is the pure helper the ServiceTargetResolver delegates
// to. Locks the contract on the 4 resolution paths + the audit-pass-1 fix:
// `[models.X]` entry with both `endpoint=None` AND `api_key_env=None` MUST
// fall through to BYOK (not silently bypass with AuthData::None).

fn build_overrides(
    models: &[(&str, &str, Option<&str>, Option<&str>)],
) -> HashMap<String, saturn::config::ModelOverride> {
    models
        .iter()
        .map(|(adapter, model, endpoint, env)| {
            (
                format!("{}::{}", adapter, model),
                saturn::config::ModelOverride {
                    endpoint: endpoint.map(str::to_string),
                    api_key_env: env.map(str::to_string),
                    byok_provider: None,
                    resolved_key: None,
                },
            )
        })
        .collect()
}

fn empty_keys() -> Arc<RwLock<ProviderKeys>> {
    Arc::new(RwLock::new(ProviderKeys::empty()))
}

fn keys_with(provider: ProviderName, value: &str) -> Arc<RwLock<ProviderKeys>> {
    let mut k = ProviderKeys::empty();
    k.set(provider, value.into());
    Arc::new(RwLock::new(k))
}

#[test]
fn resolver_substitutes_captured_key_for_built_in_adapter() {
    let overrides = HashMap::new();
    let keys = keys_with(ProviderName::Anthropic, "sk-byok-anthropic");
    let auth = resolve_byok_auth(
        &overrides,
        &keys,
        "claude-sonnet-4-6",
        AdapterKind::Anthropic,
    )
    .expect("mapped adapter must override auth");
    match auth {
        AuthData::Key(v) => assert_eq!(v, "sk-byok-anthropic"),
        other => panic!("expected AuthData::Key, got {:?}", other),
    }
}

#[test]
fn resolver_returns_authdata_none_for_built_in_with_no_key_set() {
    // BYOK-only intent: built-in adapter with no captured key gets
    // explicit `AuthData::None` (override), not pass-through to genai
    // default. The pre-LLM gate halts before dispatch with a clearer
    // message, but this is the defense-in-depth at the resolver layer.
    let overrides = HashMap::new();
    let keys = empty_keys();
    let auth = resolve_byok_auth(
        &overrides,
        &keys,
        "claude-sonnet-4-6",
        AdapterKind::Anthropic,
    )
    .expect("mapped adapter must override auth even when slot is empty");
    assert!(matches!(auth, AuthData::None));
}

#[test]
fn resolver_returns_none_option_for_unmapped_adapter_with_no_override() {
    // Audit pass 2 regression closure: unmapped adapters (Vertex /
    // Together / Fireworks / etc.) must NOT have their auth clobbered.
    // `resolve_byok_auth` returns `None` so the closure leaves the
    // service_target's pre-existing `default_auth(adapter)` env-read in
    // place. Without this, operators using `VERTEX_API_KEY` /
    // `TOGETHER_API_KEY` / etc. without a `[models.X]` entry would
    // silently hit `NoAuthData` at dispatch after this BYOK ship.
    let overrides = HashMap::new();
    let keys = keys_with(ProviderName::Anthropic, "sk-byok-anthropic");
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
        let auth = resolve_byok_auth(&overrides, &keys, "some-model", adapter);
        assert!(
            auth.is_none(),
            "unmapped adapter {:?} must NOT override auth — got {:?}",
            adapter,
            auth
        );
    }
}

#[test]
fn resolver_custom_model_with_api_key_env_routes_to_from_env() {
    // Regression lock on custom-model path (spec test 20): operator-
    // configured `[models.X.api_key_env]` MUST still produce AuthData::FromEnv
    // even after BYOK refactor.
    //
    // Lookup key matches the closure's behavior: it formats `{adapter}::{model_name}`
    // at build time and compares against `service_target.model.model_name`,
    // which genai populates with the namespaced form for `[models.X]`-style
    // custom entries (e.g. `"openai::kimi-k2.6"`).
    let overrides = build_overrides(&[("openai", "kimi-k2.6", None, Some("MOONSHOT_API_KEY"))]);
    let keys = empty_keys();
    let auth = resolve_byok_auth(&overrides, &keys, "openai::kimi-k2.6", AdapterKind::OpenAI)
        .expect("custom api_key_env must override auth");
    match auth {
        AuthData::FromEnv(env_name) => assert_eq!(env_name, "MOONSHOT_API_KEY"),
        other => panic!(
            "expected AuthData::FromEnv(\"MOONSHOT_API_KEY\"), got {:?}",
            other
        ),
    }
}

#[test]
fn resolver_custom_model_without_api_key_env_falls_through_to_byok() {
    // Audit-pass-1 regression lock (Resolver M1): `[models.X]` registered
    // with endpoint=None + api_key_env=None for a built-in adapter MUST
    // fall through to BYOK lookup, NOT silently bypass to AuthData::None
    // while a captured key sits unused.
    let overrides = build_overrides(&[("anthropic", "claude-haiku-4-5", None, None)]);
    let keys = keys_with(ProviderName::Anthropic, "sk-from-byok");
    let auth = resolve_byok_auth(
        &overrides,
        &keys,
        "anthropic::claude-haiku-4-5",
        AdapterKind::Anthropic,
    )
    .expect("custom override on mapped adapter must override auth");
    match auth {
        AuthData::Key(v) => assert_eq!(
            v, "sk-from-byok",
            "custom-model with no api_key_env must fall through to BYOK lookup"
        ),
        other => panic!(
            "expected AuthData::Key from BYOK fallthrough, got {:?} (Resolver M1 regression!)",
            other
        ),
    }
}

#[test]
fn resolver_custom_model_overrides_endpoint_independently_of_auth() {
    // Endpoint override + api_key_env=None should still resolve auth via
    // BYOK. Locked here so a future refactor can't re-couple them.
    let overrides =
        build_overrides(&[("openai", "my-proxy", Some("https://proxy.example/v1"), None)]);
    let keys = keys_with(ProviderName::OpenAI, "sk-byok-openai");
    let auth = resolve_byok_auth(&overrides, &keys, "openai::my-proxy", AdapterKind::OpenAI)
        .expect("mapped adapter must override auth (BYOK lookup on endpoint-only entry)");
    match auth {
        AuthData::Key(v) => assert_eq!(v, "sk-byok-openai"),
        other => panic!(
            "endpoint-only custom override must still BYOK auth; got {:?}",
            other
        ),
    }
}

// ---------------------------------------------------------------------------
// Dispatcher halt-path routing (T2 spec coverage)
// ---------------------------------------------------------------------------

#[test]
fn dispatcher_halt_message_for_missing_provider_key_names_the_adapter_and_settings_path() {
    let err = ExecutorError::MissingProviderKey {
        adapter: "anthropic".into(),
    };
    let msg = halt_message_for_error(&err).expect("MissingProviderKey must halt");
    assert!(
        msg.contains("anthropic"),
        "msg must name the adapter: {}",
        msg
    );
    assert!(
        msg.contains("/settings/provider-keys"),
        "msg must point operator at the UI: {}",
        msg
    );
}

#[test]
fn dispatcher_halt_message_for_non_halting_variants_returns_none() {
    // Exhaustive non-halting set: NoMessage / Tool / Database / Compaction
    // all fall through to the catch-all `_` arm in `halt_message_for_error`.
    // Locking exhaustively so a future contributor splitting `Database` or
    // `Compaction` into a halting branch must explicitly update this test.
    assert!(halt_message_for_error(&ExecutorError::NoMessage).is_none());
    assert!(halt_message_for_error(&ExecutorError::Tool("x".into())).is_none());
    assert!(halt_message_for_error(&ExecutorError::Database(sqlx::Error::RowNotFound)).is_none());
    assert!(halt_message_for_error(&ExecutorError::Compaction(
        saturn::context::CompactionError::NoSummary
    ))
    .is_none());
}

#[tokio::test]
async fn agent_transitions_to_errored_on_missing_provider_key_halt_round_trip() {
    // Chain the dispatcher's full BYOK halt contract:
    //   1. `check_provider_key_required` produces a real `MissingProviderKey`
    //      from an empty `ProviderKeys` store + an Anthropic-routed model.
    //   2. `halt_message_for_error` derives the operator-visible message.
    //   3. `halt_agent_on_llm_error` flips the agent row to `Errored` and
    //      emits `AgentErrored` / `AgentStatusChanged` on the broadcaster.
    //
    // Only the literal `ExecutorContext::execute` → `tokio::spawn` boundary
    // is skipped — every other link in the dispatch-to-halt chain is
    // exercised with real (not synthesized) values, closing the spec test
    // 19 gap that the prior pure-fn-only test left open.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "ResearcherA", None).await;
    db::transition_agent_status(&pool, &agent.id, AgentStatus::Idle, AgentStatus::Executing)
        .await
        .unwrap();

    // Step 1: real gate check, real error.
    let keys = empty_keys();
    let err = check_provider_key_required("claude-sonnet-4-6", &keys, &HashMap::new())
        .expect("gate must produce MissingProviderKey for empty store + Anthropic model");
    match &err {
        ExecutorError::MissingProviderKey { adapter } => assert_eq!(adapter, "anthropic"),
        other => panic!("expected MissingProviderKey, got {:?}", other),
    }

    // Step 2: real message derivation.
    let msg = halt_message_for_error(&err).expect("MissingProviderKey must produce a halt message");

    // Step 3: real DB + SSE side effects.
    let (events_tx, mut rx) = broadcast::channel::<SystemEvent>(16);
    let halted = halt_agent_on_llm_error(&pool, &events_tx, &agent.id, &msg).await;
    assert!(halted, "halt must succeed for an Executing agent");

    let row = db::get_agent(&pool, &agent.id).await.unwrap().unwrap();
    assert_eq!(row.status, AgentStatus::Errored);
    let stored_msg = row.error_message.unwrap_or_default();
    assert!(
        stored_msg.contains("no provider key set for 'anthropic'"),
        "stored error_message must carry the BYOK halt text: {}",
        stored_msg
    );
    assert!(
        stored_msg.contains("/settings/provider-keys"),
        "stored error_message must include the UI redirect path: {}",
        stored_msg
    );

    // Drain the broadcaster; expect AgentStatusChanged + AgentErrored.
    let mut saw_errored = false;
    while let Ok(event) = rx.try_recv() {
        if let SystemEvent::AgentErrored { id, error_message } = event {
            assert_eq!(id, agent.id);
            assert!(error_message.contains("/settings/provider-keys"));
            saw_errored = true;
        }
    }
    assert!(saw_errored, "halt must emit AgentErrored");
}

// ---------------------------------------------------------------------------
// Pre-LLM gate: documented escapes (Vertex / non-BYOK namespaced adapters)
// ---------------------------------------------------------------------------

#[test]
fn pre_llm_gate_passes_for_vertex_namespaced_model() {
    // Vertex uses gcloud ADC, not API keys — `from_model("vertex::claude-…")`
    // resolves to `AdapterKind::Vertex` which `ProviderName::from_adapter_kind`
    // returns None for, so the gate intentionally passes. Locked here so a
    // future BYOK expansion to Vertex must explicitly decide what to do
    // (and update this test).
    let keys = empty_keys();
    assert!(
        check_provider_key_required("vertex::claude-sonnet-4-6", &keys, &HashMap::new()).is_none()
    );
}

#[test]
fn pre_llm_gate_passes_for_together_namespaced_model() {
    // Same intentional pass-through as Vertex — Together is operator-
    // configurable via `[models.X.api_key_env]` rather than BYOK today.
    let keys = empty_keys();
    assert!(check_provider_key_required(
        "together::meta-llama/Llama-3-8b-chat-hf",
        &keys,
        &HashMap::new()
    )
    .is_none());
}

#[test]
fn pre_llm_gate_passes_when_custom_api_key_env_routes_through_mapped_adapter() {
    // Audit pass 3 regression closure: a `[models.X]` entry with
    // `adapter="openai"` + `api_key_env="MOONSHOT_API_KEY"` (operator
    // routes Kimi/Moonshot through the OpenAI adapter shape) MUST NOT
    // be halted by the pre-LLM gate just because the OpenAI BYOK slot
    // is empty. The resolver would correctly read `MOONSHOT_API_KEY` at
    // dispatch — the gate must mirror that behavior. Without the
    // overrides-aware check the gate would false-halt every dispatch of
    // such a model on an instance that hasn't set an OpenAI BYOK key.
    let mut overrides = HashMap::new();
    overrides.insert(
        "openai::kimi-k2.6".to_string(),
        saturn::config::ModelOverride {
            endpoint: None,
            api_key_env: Some("MOONSHOT_API_KEY".to_string()),
            byok_provider: None,
            resolved_key: None,
        },
    );
    let keys = empty_keys();
    assert!(
        check_provider_key_required("openai::kimi-k2.6", &keys, &overrides).is_none(),
        "gate must defer to custom api_key_env when set, not halt on empty BYOK slot"
    );
}

#[test]
fn pre_llm_gate_still_halts_for_mapped_adapter_without_custom_env_override() {
    // Companion to the previous test — verify the override check is
    // gated on `api_key_env` actually being Some. An entry with only an
    // endpoint override (and the adapter is mapped) MUST still trigger
    // BYOK halt when the slot is empty, matching the resolver's
    // BYOK-fallthrough behavior.
    let mut overrides = HashMap::new();
    overrides.insert(
        "anthropic::claude-haiku-4-5".to_string(),
        saturn::config::ModelOverride {
            endpoint: Some("https://proxy.example/v1".to_string()),
            api_key_env: None,
            byok_provider: None,
            resolved_key: None,
        },
    );
    let keys = empty_keys();
    let err = check_provider_key_required("anthropic::claude-haiku-4-5", &keys, &overrides);
    assert!(
        matches!(err, Some(ExecutorError::MissingProviderKey { .. })),
        "endpoint-only override must NOT bypass BYOK halt; got {:?}",
        err
    );
}

// ---------------------------------------------------------------------------
// Sentinel-user invariants
// ---------------------------------------------------------------------------

#[tokio::test]
async fn system_user_is_filtered_from_get_users() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/users")
                .header("Cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = crate::common::body_json(resp).await;
    let users = body.as_array().expect("users should be an array");
    for user in users {
        assert_ne!(
            user["id"].as_str(),
            Some(SYSTEM_USER_ID),
            "system user must not appear in GET /users"
        );
    }
}

#[tokio::test]
async fn login_rejects_display_name_system_case_insensitive() {
    let (app, _pool) = crate::common::test_app().await;
    for name in ["system", "System", "SYSTEM", "SyStEm"] {
        let body = format!(r#"{{"display_name":"{}"}}"#, name);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/login")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "login must reject display_name '{}'",
            name
        );
    }
}

#[tokio::test]
async fn check_user_name_available_rejects_system() {
    let pool = crate::common::test_pool().await;
    assert!(db::check_user_name_available(&pool, "system")
        .await
        .is_err());
    assert!(db::check_user_name_available(&pool, "System")
        .await
        .is_err());
}

#[tokio::test]
async fn check_agent_name_available_rejects_system() {
    let pool = crate::common::test_pool().await;
    assert!(db::check_agent_name_available(&pool, "system")
        .await
        .is_err());
    assert!(db::check_agent_name_available(&pool, "SYSTEM")
        .await
        .is_err());
}

// ---------------------------------------------------------------------------
// Pre-LLM gate (executor)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pre_llm_gate_errors_when_anthropic_key_missing() {
    // Empty ProviderKeys + a model that resolves to Anthropic → gate fires.
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    let err = check_provider_key_required("claude-sonnet-4-6", &keys, &HashMap::new())
        .expect("gate must fire for empty store + Anthropic model");
    match err {
        ExecutorError::MissingProviderKey { adapter } => assert_eq!(adapter, "anthropic"),
        other => panic!("expected MissingProviderKey, got {:?}", other),
    }
}

#[tokio::test]
async fn pre_llm_gate_passes_when_key_set() {
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::Anthropic, "k".into());
    let keys = Arc::new(RwLock::new(store));
    assert!(check_provider_key_required("claude-sonnet-4-6", &keys, &HashMap::new()).is_none());
}

#[tokio::test]
async fn pre_llm_gate_passes_for_unmapped_adapter() {
    // Ollama isn't BYOK-routed — gate must not fire even with empty store.
    // Use an Ollama-style model name (anything that doesn't match the
    // built-in prefixes falls through to Ollama in genai).
    let keys = Arc::new(RwLock::new(ProviderKeys::empty()));
    assert!(
        check_provider_key_required("llama-3.1-8b-arbitrary", &keys, &HashMap::new()).is_none()
    );
}

#[tokio::test]
async fn pre_llm_gate_routes_openai_resp_to_openai_slot() {
    // gpt-5 / codex models route to OpenAIResp adapter — they share the
    // OpenAI key slot in our BYOK store.
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::OpenAI, "sk-oa".into());
    let keys = Arc::new(RwLock::new(store));
    assert!(check_provider_key_required("gpt-5-mini", &keys, &HashMap::new()).is_none());
}

// ---------------------------------------------------------------------------
// Moonshot-specific BYOK routing (see (private notes))
//
// Moonshot is the first BYOK provider that doesn't map 1:1 to a genai
// `AdapterKind`. It runs through `AdapterKind::OpenAI` with a Moonshot
// endpoint via the `kimi` model alias; disambiguation between "real OpenAI"
// and "Moonshot-via-OpenAI" happens at the alias layer via
// `ModelConfig.byok_provider`. The PROVIDER is `Moonshot` (company name,
// matches the `MOONSHOT_API_KEY` env convention); the model ALIAS stays
// `kimi` (model family name, the `-m kimi` CLI flag).
// ---------------------------------------------------------------------------

fn kimi_alias_overrides() -> HashMap<String, saturn::config::ModelOverride> {
    let mut overrides = HashMap::new();
    overrides.insert(
        "openai::kimi-k2.6".to_string(),
        saturn::config::ModelOverride {
            endpoint: Some("https://api.moonshot.ai/v1/".to_string()),
            api_key_env: None,
            byok_provider: Some(ProviderName::Moonshot),
            resolved_key: None,
        },
    );
    overrides
}

#[test]
fn provider_name_moonshot_round_trips_through_parse_and_as_str() {
    assert_eq!(ProviderName::Moonshot.as_str(), "moonshot");
    assert_eq!(
        ProviderName::parse("moonshot"),
        Some(ProviderName::Moonshot)
    );
    assert!(ProviderName::all().contains(&ProviderName::Moonshot));
}

#[test]
fn from_adapter_kind_openai_does_not_route_to_moonshot() {
    // Regression lock on the disambiguation invariant: real-OpenAI dispatches
    // (gpt-4o, etc.) must continue to look up the OpenAI BYOK slot, NOT
    // the Moonshot slot. Adding a `Moonshot` arm to `from_adapter_kind` would
    // silently make every real-OpenAI request steal the Moonshot key.
    assert_eq!(
        ProviderName::from_adapter_kind(AdapterKind::OpenAI),
        Some(ProviderName::OpenAI),
        "OpenAI adapter must NOT route to Moonshot at the adapter-kind layer"
    );
    assert_eq!(
        ProviderName::from_adapter_kind(AdapterKind::OpenAIResp),
        Some(ProviderName::OpenAI),
    );
}

#[test]
fn debug_impl_does_not_leak_moonshot_value() {
    let mut keys = ProviderKeys::empty();
    keys.set(ProviderName::Moonshot, "sk-moonshot-do-not-leak".into());
    let dbg = format!("{:?}", keys);
    assert!(
        !dbg.contains("sk-moonshot-do-not-leak"),
        "moonshot value leaked into Debug output: {}",
        dbg
    );
    assert!(dbg.contains("moonshot"));
}

#[test]
fn status_summary_includes_moonshot_slot() {
    let keys = ProviderKeys::empty();
    let summary = keys.status_summary();
    assert_eq!(summary.get("moonshot"), Some(&false));
    assert_eq!(summary.len(), ProviderName::all().len());
}

#[test]
fn validate_model_config_rejects_both_api_key_env_and_byok_provider() {
    let mc = saturn::config::ModelConfig {
        adapter: "openai".to_string(),
        model_name: "kimi-k2.6".to_string(),
        endpoint: None,
        api_key_env: Some("MOONSHOT_API_KEY".to_string()),
        byok_provider: Some(ProviderName::Moonshot),
    };
    let err = saturn::config::validate_model_config("foo", &mc)
        .expect_err("mutual-exclusion check must fail when both fields set");
    assert!(err.contains("api_key_env"));
    assert!(err.contains("byok_provider"));
    assert!(err.contains("[models.foo]"));
}

#[test]
fn validate_model_config_accepts_either_field_alone() {
    let env_only = saturn::config::ModelConfig {
        adapter: "openai".to_string(),
        model_name: "kimi-k2.6".to_string(),
        endpoint: None,
        api_key_env: Some("MOONSHOT_API_KEY".to_string()),
        byok_provider: None,
    };
    saturn::config::validate_model_config("env_only", &env_only).expect("env-only valid");

    let byok_only = saturn::config::ModelConfig {
        adapter: "openai".to_string(),
        model_name: "kimi-k2.6".to_string(),
        endpoint: None,
        api_key_env: None,
        byok_provider: Some(ProviderName::Moonshot),
    };
    saturn::config::validate_model_config("byok_only", &byok_only).expect("byok-only valid");
}

#[test]
fn builtin_kimi_alias_resolves_to_moonshot_endpoint_and_k26_model() {
    let cfg = saturn::config::Config::default();
    let resolved = cfg.resolve_model("kimi");
    assert_eq!(
        resolved, "openai::kimi-k2.6",
        "built-in kimi alias must resolve to the Moonshot-shaped genai model string"
    );

    let merged = cfg.merged_models();
    let mc = merged
        .get("kimi")
        .expect("kimi alias must be in merged map");
    assert_eq!(mc.adapter, "openai");
    assert_eq!(mc.model_name, "kimi-k2.6");
    assert_eq!(
        mc.endpoint.as_deref(),
        Some("https://api.moonshot.ai/v1/"),
        "built-in kimi alias must point at the Moonshot endpoint"
    );
    assert_eq!(mc.byok_provider, Some(ProviderName::Moonshot));
    assert!(mc.api_key_env.is_none());
}

#[test]
fn user_kimi_alias_overrides_builtin() {
    // Operator can override the built-in by setting [models.kimi] with a
    // different model_name (e.g. pinning a newer Moonshot version or
    // pointing at a private deployment).
    let mut cfg = saturn::config::Config::default();
    cfg.models.insert(
        "kimi".to_string(),
        saturn::config::ModelConfig {
            adapter: "openai".to_string(),
            model_name: "kimi-k2.7-preview".to_string(),
            endpoint: Some("https://moonshot.internal/v1".to_string()),
            api_key_env: None,
            byok_provider: Some(ProviderName::Moonshot),
        },
    );
    let resolved = cfg.resolve_model("kimi");
    assert_eq!(
        resolved, "openai::kimi-k2.7-preview",
        "operator [models.kimi] must win over the built-in"
    );
    let merged = cfg.merged_models();
    let mc = merged.get("kimi").unwrap();
    assert_eq!(mc.endpoint.as_deref(), Some("https://moonshot.internal/v1"));
}

#[test]
fn resolver_uses_moonshot_byok_key_when_dispatching_kimi_alias() {
    // Both Moonshot and OpenAI BYOK slots are set. Dispatching the kimi alias
    // (which sets byok_provider=Some(Moonshot) at the alias level) must hand
    // genai the Moonshot key, NOT the OpenAI key — even though the adapter
    // kind is OpenAI.
    let overrides = kimi_alias_overrides();
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::Moonshot, "sk-moonshot-byok".into());
    store.set(ProviderName::OpenAI, "sk-openai-byok".into());
    let keys = Arc::new(RwLock::new(store));

    let auth = resolve_byok_auth(&overrides, &keys, "openai::kimi-k2.6", AdapterKind::OpenAI)
        .expect("kimi alias dispatch must override auth");
    match auth {
        AuthData::Key(v) => assert_eq!(
            v, "sk-moonshot-byok",
            "kimi alias must route to Moonshot BYOK slot, not OpenAI"
        ),
        other => panic!("expected AuthData::Key(sk-moonshot-byok), got {:?}", other),
    }
}

#[test]
fn resolver_uses_openai_byok_key_when_dispatching_real_openai_model() {
    // Companion to the previous test: dispatching a vanilla OpenAI model
    // (not via the kimi alias) must continue to route to the OpenAI BYOK
    // slot even when a Moonshot key is also set. Regression lock that the
    // Moonshot key cannot leak into real-OpenAI requests.
    let overrides = kimi_alias_overrides();
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::Moonshot, "sk-moonshot-byok".into());
    store.set(ProviderName::OpenAI, "sk-openai-byok".into());
    let keys = Arc::new(RwLock::new(store));

    let auth = resolve_byok_auth(&overrides, &keys, "gpt-4o", AdapterKind::OpenAI)
        .expect("OpenAI adapter must override auth");
    match auth {
        AuthData::Key(v) => assert_eq!(
            v, "sk-openai-byok",
            "real OpenAI dispatch must NOT steal the Moonshot key"
        ),
        other => panic!("expected AuthData::Key(sk-openai-byok), got {:?}", other),
    }
}

#[test]
fn pre_llm_gate_errors_when_moonshot_key_missing_and_alias_dispatched() {
    let overrides = kimi_alias_overrides();
    let keys = empty_keys();
    let err = check_provider_key_required("openai::kimi-k2.6", &keys, &overrides);
    match err {
        Some(ExecutorError::MissingProviderKey { adapter }) => assert_eq!(
            adapter, "moonshot",
            "halt reason must name `moonshot`, not `openai` — that's what the user sees"
        ),
        other => panic!(
            "expected MissingProviderKey {{ adapter: moonshot }}, got {:?}",
            other
        ),
    }
}

#[test]
fn pre_llm_gate_passes_when_moonshot_key_set_even_if_openai_missing() {
    // Routing-per-alias regression lock: a moonshot-only deploy (Moonshot BYOK
    // set, OpenAI BYOK empty) must dispatch the kimi alias cleanly. Without
    // the alias-aware gate, this would false-halt on the empty OpenAI slot
    // since the kimi alias goes through `AdapterKind::OpenAI`.
    let overrides = kimi_alias_overrides();
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::Moonshot, "sk-moonshot-byok".into());
    let keys = Arc::new(RwLock::new(store));
    assert!(
        check_provider_key_required("openai::kimi-k2.6", &keys, &overrides).is_none(),
        "kimi alias with Moonshot BYOK set must dispatch without halt"
    );
}

#[test]
fn pre_llm_gate_still_halts_for_real_openai_when_only_moonshot_set() {
    // Inverse of the previous test: Moonshot key set but OpenAI key not, then
    // dispatching a vanilla OpenAI model must still halt on the empty
    // OpenAI slot. Locks that Moonshot doesn't paper over real-OpenAI BYOK.
    let overrides = kimi_alias_overrides();
    let mut store = ProviderKeys::empty();
    store.set(ProviderName::Moonshot, "sk-moonshot-byok".into());
    let keys = Arc::new(RwLock::new(store));
    let err = check_provider_key_required("gpt-4o", &keys, &overrides);
    match err {
        Some(ExecutorError::MissingProviderKey { adapter }) => assert_eq!(
            adapter, "openai",
            "halt must name OpenAI when a real-OpenAI dispatch is missing the key"
        ),
        other => panic!(
            "expected MissingProviderKey {{ adapter: openai }}, got {:?}",
            other
        ),
    }
}

#[tokio::test]
async fn post_provider_key_accepts_moonshot_and_round_trips() {
    let (app, _pool, cookie) = crate::common::test_app_authed().await;
    let body = serde_json::json!({"provider": "moonshot", "value": "sk-moonshot-test"}).to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/provider-keys")
                .header("cookie", cookie.clone())
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/provider-keys")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let summary: serde_json::Value = crate::common::body_json(resp).await;
    assert_eq!(
        summary.get("moonshot"),
        Some(&serde_json::Value::Bool(true))
    );
}
