//! SSRF-guard coverage for the paths that can fire agent-controlled outbound
//! HTTP: the `create_http_integration`/`update_http_integration` tools and the
//! `http_integration::exec` runtime.

use crate::common::{create_test_agent, exec_tool, scalar, test_pool, ToolResultExt};
use saturn::db;
use serde_json::{json, Value};
use sqlx::SqlitePool;

/// `kind=http` GET row written straight to the DB, bypassing the create-time
/// gate, so the runtime gate is what rejects it.
async fn seed_url(pool: &SqlitePool, user_id: &str, url: &str, extra: Value) -> db::Integration {
    let mut config = json!({
        "url": url,
        "method": "GET",
        "headers": {},
        "body_schema": {},
        "auth_kind": "none",
        "credential_status": "none",
        "tool_name": "ssrf_test",
        "tool_description": "SSRF test"
    });
    for (field, value) in extra.as_object().unwrap() {
        config[field] = value.clone();
    }
    let config = config.to_string();
    db::create_integration(
        pool,
        "http",
        "http",
        "ssrf-test",
        &config,
        true,
        "self_only",
        "user",
        user_id,
    )
    .await
    .unwrap()
}

async fn run(pool: &SqlitePool, int: &db::Integration) -> String {
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    saturn::tools::http_integration::exec(int, &json!({}), pool, "test-agent", &key)
        .await
        .err()
}

#[tokio::test]
async fn runtime_rejects_metadata_loopback_and_rfc1918_urls() {
    let pool = test_pool().await;
    let user_id = db::create_or_get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .id;
    for (url, ip) in [
        (
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "169.254.169.254",
        ),
        ("http://127.0.0.1:3000/api/v1/agents", "127.0.0.1"),
        ("http://10.0.0.5/internal-admin", "10.0.0.5"),
    ] {
        let int = seed_url(&pool, &user_id, url, json!({})).await;
        let e = run(&pool, &int).await;
        assert!(
            e.contains("URL rejected") && e.contains(ip),
            "{url}: expected a URL rejection citing {ip}, got: {e}"
        );
    }
}

/// Runtime SSRF check must run AFTER `{{$credential}}` substitution, or a
/// credential decrypting to a private IP could bend the host past it.
#[tokio::test]
async fn runtime_rejects_credential_substituted_to_private_host() {
    let pool = test_pool().await;
    let user_id = db::create_or_get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .id;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let blob = saturn::credentials::encrypt(&key, "169.254.169.254");
    let cred_name = "ssrf-host-bend-test";
    let cred = db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();
    let extra = json!({
        "auth_kind": "url_inline",
        "credential_status": "set",
        "credential_lookup_name": cred_name,
    });
    let int = seed_url(&pool, &user_id, "http://{{$credential}}/path", extra).await;
    db::set_integration_credential(&pool, &int.id, &cred.id)
        .await
        .unwrap();
    let int = db::get_integration(&pool, &int.id).await.unwrap().unwrap();

    let e = run(&pool, &int).await;
    assert!(
        e.contains("URL rejected") && e.contains("169.254.169.254"),
        "credential substitution must not bend the host past the guard: {e}"
    );
}

const PUBLIC_URL: &str = "http://93.184.216.34/hook";

fn create_args(url: &str, headers: Value) -> Value {
    json!({
        "name": "guarded",
        "url": url,
        "method": "POST",
        "headers": headers,
        "body_schema": { "type": "object" },
        "auth_kind": "none",
        "tool_name": "guarded_post",
        "tool_description": "guarded"
    })
}

async fn http_integration_count(pool: &SqlitePool) -> i64 {
    scalar(
        pool,
        "SELECT COUNT(*) FROM integrations WHERE kind = 'http'",
        &[],
    )
    .await
}

#[tokio::test]
async fn create_tool_rejects_private_url_and_forbidden_headers_before_any_write() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    let create = |args| exec_tool(&pool, &agent.id, "create_http_integration", args);
    for url in [
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1:3000/api/v1/agents",
        "http://10.0.0.5/internal-admin",
    ] {
        let err = create(create_args(url, json!({}))).await.err();
        assert!(err.contains("URL rejected"), "{url}: {err}");
    }
    for header in ["Authorization", "cookie", "Host", "Proxy-Authorization"] {
        create(create_args(PUBLIC_URL, json!({ header: "x" })))
            .await
            .err();
    }
    assert_eq!(http_integration_count(&pool).await, 0);
}

/// Closes create-benign-then-edit-malicious: update re-runs both write gates.
#[tokio::test]
async fn update_tool_rejects_private_url_and_forbidden_headers() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    let run = |name, args| exec_tool(&pool, &agent.id, name, args);
    let created = run(
        "create_http_integration",
        create_args(PUBLIC_URL, json!({})),
    )
    .await
    .ok();
    let id = created["integration_id"].as_str().unwrap();
    let before = db::get_integration(&pool, id)
        .await
        .unwrap()
        .unwrap()
        .config;

    let url = json!({ "integration_id": id, "url": "http://169.254.169.254/" });
    let err = run("update_http_integration", url).await.err();
    assert!(err.contains("URL rejected"), "{err}");
    let headers = json!({ "integration_id": id, "headers": { "Cookie": "session=x" } });
    run("update_http_integration", headers).await.err();

    let after = db::get_integration(&pool, id)
        .await
        .unwrap()
        .unwrap()
        .config;
    assert_eq!(after["url"], before["url"]);
    assert_eq!(after["headers"], before["headers"]);
}
