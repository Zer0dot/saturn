//! SSRF-guard coverage for the paths that can fire agent-controlled outbound
//! HTTP: the `create_http_integration`/`update_http_integration` tools, the
//! `http_integration::exec` runtime, and `POST /integrations/:id/test`.
//! Redirect non-following lives in `http_integration_redirect_policy.rs`.

use crate::common::*;
use saturn::tools::ToolResult;

/// Builds an Integration row directly in the DB, bypassing the create-time
/// gate, with a stored URL to test the runtime gate against.
async fn seed_integration_with_url(pool: &sqlx::SqlitePool, url: &str) -> saturn::db::Integration {
    let user_id = saturn::db::get_user_by_name(pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;
    let int = saturn::db::create_integration(
        pool,
        "http",
        "http",
        "ssrf-test",
        &serde_json::json!({
            "url": url,
            "method": "GET",
            "headers": {},
            "body_schema": {},
            "auth_kind": "none",
            "credential_status": "none",
            "tool_name": "ssrf_test",
            "tool_description": "SSRF test"
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    saturn::db::get_integration(pool, &int.id)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn runtime_rejects_aws_metadata_url() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);

    let int = seed_integration_with_url(
        &pool,
        "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
    )
    .await;

    let result = saturn::tools::http_integration::exec(
        &int,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;

    match result {
        ToolResult::Error(e) => {
            assert!(
                e.contains("URL rejected") && e.contains("169.254.169.254"),
                "expected URL-rejection error citing the metadata IP, got: {}",
                e
            );
        }
        ToolResult::Success(v) => {
            panic!("expected ToolResult::Error, got Success: {}", v)
        }
        ToolResult::SuccessWithBinary(v, _) => {
            panic!("expected ToolResult::Error, got SuccessWithBinary: {}", v)
        }
    }
}

#[tokio::test]
async fn runtime_rejects_loopback_url() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);

    let int = seed_integration_with_url(&pool, "http://127.0.0.1:3000/api/v1/agents").await;

    let result = saturn::tools::http_integration::exec(
        &int,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;

    match result {
        ToolResult::Error(e) => {
            assert!(
                e.contains("URL rejected") && e.contains("127.0.0.1"),
                "expected URL-rejection error citing the loopback IP, got: {}",
                e
            );
        }
        ToolResult::Success(v) => {
            panic!("expected ToolResult::Error, got Success: {}", v)
        }
        ToolResult::SuccessWithBinary(v, _) => {
            panic!("expected ToolResult::Error, got SuccessWithBinary: {}", v)
        }
    }
}

#[tokio::test]
async fn runtime_rejects_rfc1918_url() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);

    let int = seed_integration_with_url(&pool, "http://10.0.0.5/internal-admin").await;

    let result = saturn::tools::http_integration::exec(
        &int,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;

    match result {
        ToolResult::Error(e) => {
            assert!(
                e.contains("URL rejected") && e.contains("10.0.0.5"),
                "expected URL-rejection error citing the RFC1918 IP, got: {}",
                e
            );
        }
        ToolResult::Success(v) => {
            panic!("expected ToolResult::Error, got Success: {}", v)
        }
        ToolResult::SuccessWithBinary(v, _) => {
            panic!("expected ToolResult::Error, got SuccessWithBinary: {}", v)
        }
    }
}

/// Runtime SSRF check must run AFTER `{{$credential}}` substitution, or a
/// credential decrypting to a private IP could bend the host past it.
/// Writes directly to the DB to bypass the create-time host-template gate.
#[tokio::test]
async fn runtime_rejects_credential_substituted_to_private_host() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Credential plaintext is a cloud-metadata IP — anyone controlling
    // credential collection could steer a url_inline host this way.
    let blob = saturn::credentials::encrypt(&key, "169.254.169.254");
    let cred_name = "ssrf-host-bend-test";
    let cred = saturn::db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();

    // Host-templated URL: create-time validation rejects `{{$credential}}`
    // in host position, so write directly to the DB to hit the runtime path.
    let int = saturn::db::create_integration(
        &pool,
        "http",
        "http",
        "host-bend",
        &serde_json::json!({
            "url": "http://{{$credential}}/path",
            "method": "GET",
            "headers": {},
            "body_schema": {},
            "auth_kind": "url_inline",
            "credential_status": "set",
            "tool_name": "host_bend",
            "tool_description": "credential-substituted host test",
            "credential_lookup_name": cred_name,
        })
        .to_string(),
        true,
        "self_only",
        "user",
        &user_id,
    )
    .await
    .unwrap();
    saturn::db::set_integration_credential(&pool, &int.id, &cred.id)
        .await
        .unwrap();
    let int_loaded = saturn::db::get_integration(&pool, &int.id)
        .await
        .unwrap()
        .unwrap();

    let result = saturn::tools::http_integration::exec(
        &int_loaded,
        &serde_json::json!({}),
        &pool,
        "test-agent",
        &key,
    )
    .await;

    match result {
        ToolResult::Error(e) => {
            assert!(
                e.contains("URL rejected") && e.contains("169.254.169.254"),
                "expected runtime URL rejection citing the metadata IP, got: {}",
                e
            );
        }
        ToolResult::Success(v) => {
            panic!(
                "expected ToolResult::Error — credential substitution bent the host \
                 past the SSRF gate; got Success: {}",
                v
            )
        }
        ToolResult::SuccessWithBinary(v, _) => {
            panic!("expected ToolResult::Error, got SuccessWithBinary: {}", v)
        }
    }
}

const PUBLIC_URL: &str = "http://93.184.216.34/hook";

fn create_args(url: &str, headers: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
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

async fn http_integration_count(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM integrations WHERE kind = 'http'")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn expect_error(result: ToolResult) -> String {
    match result {
        ToolResult::Error(e) => e,
        ToolResult::Success(v) | ToolResult::SuccessWithBinary(v, _) => {
            panic!("expected ToolResult::Error, got Success: {v}")
        }
    }
}

async fn create_public_integration(pool: &sqlx::SqlitePool, agent_id: &str) -> String {
    let result = exec_tool(
        pool,
        agent_id,
        "create_http_integration",
        create_args(PUBLIC_URL, serde_json::json!({})),
    )
    .await;
    match result {
        ToolResult::Success(v) => v["integration_id"]
            .as_str()
            .unwrap_or_else(|| panic!("integration_id missing: {v}"))
            .to_string(),
        ToolResult::Error(e) => panic!("public create failed: {e}"),
        ToolResult::SuccessWithBinary(v, _) => panic!("unexpected binary: {v}"),
    }
}

async fn stored_config(pool: &sqlx::SqlitePool, id: &str) -> serde_json::Value {
    let int = saturn::db::get_integration(pool, id)
        .await
        .unwrap()
        .unwrap();
    int.config
}

#[tokio::test]
async fn create_tool_rejects_private_url_before_any_write() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    for url in [
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1:3000/api/v1/agents",
        "http://10.0.0.5/internal-admin",
    ] {
        let result = exec_tool(
            &pool,
            &agent.id,
            "create_http_integration",
            create_args(url, serde_json::json!({})),
        )
        .await;
        let err = expect_error(result);
        assert!(err.contains("URL rejected"), "{url}: {err}");
    }
    assert_eq!(http_integration_count(&pool).await, 0);
}

#[tokio::test]
async fn create_tool_rejects_forbidden_headers_before_any_write() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    for header in ["Authorization", "cookie", "Host", "Proxy-Authorization"] {
        let result = exec_tool(
            &pool,
            &agent.id,
            "create_http_integration",
            create_args(PUBLIC_URL, serde_json::json!({ header: "x" })),
        )
        .await;
        expect_error(result);
    }
    assert_eq!(http_integration_count(&pool).await, 0);
}

/// Closes create-benign-then-edit-malicious: update re-runs both write gates.
#[tokio::test]
async fn update_tool_rejects_private_url_and_forbidden_headers() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "creator", None).await;
    let id = create_public_integration(&pool, &agent.id).await;
    let before = stored_config(&pool, &id).await;

    let err = expect_error(
        exec_tool(
            &pool,
            &agent.id,
            "update_http_integration",
            serde_json::json!({ "integration_id": id, "url": "http://169.254.169.254/" }),
        )
        .await,
    );
    assert!(err.contains("URL rejected"), "{err}");
    expect_error(
        exec_tool(
            &pool,
            &agent.id,
            "update_http_integration",
            serde_json::json!({ "integration_id": id, "headers": { "Cookie": "session=x" } }),
        )
        .await,
    );

    let after = stored_config(&pool, &id).await;
    assert_eq!(after["url"], before["url"]);
    assert_eq!(after["headers"], before["headers"]);
}
