//! SSRF-guard coverage for the four paths that can fire agent-controlled
//! outbound HTTP: `create_http_integration`/`update_http_integration` tools
//! (source-level checks — exec is private, needs a full ToolContext to test
//! behaviorally), `http_integration::exec` runtime (behavioral, below), and
//! `POST /integrations/:id/test` (pre-existing guard, locked here). Also
//! locks `Policy::none()` on the runtime client so a public→private redirect
//! can't bypass it.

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

/// Source guard: `create_http_integration::exec` must call the SSRF validator.
#[test]
fn create_http_integration_invokes_ssrf_guard() {
    let src = include_str!("../../src/tools/create_http_integration.rs");
    assert!(
        src.contains("validate_url_for_ssrf"),
        "create_http_integration.rs no longer calls validate_url_for_ssrf — \
         the SSRF gate at create time has been removed. Restore the call."
    );
}

/// Source guard: `update_http_integration::exec` must call the SSRF validator
/// on URL update — closes the create-benign-then-edit-malicious attack.
#[test]
fn update_http_integration_invokes_ssrf_guard() {
    let src = include_str!("../../src/tools/update_http_integration.rs");
    assert!(
        src.contains("validate_url_for_ssrf"),
        "update_http_integration.rs no longer calls validate_url_for_ssrf — \
         agent can now bypass the create-time gate by editing the URL post-create."
    );
}

/// Source guard: the agent-tool create path must reject forbidden headers
/// (Authorization/Cookie/Host/Proxy-*) before any DB write — REST is covered
/// behaviorally in `tests/integrations.rs`; the tool path needs a ToolContext.
#[test]
fn create_http_integration_validates_header_names() {
    let src = include_str!("../../src/tools/create_http_integration.rs");
    assert!(
        src.contains("ssrf_guard::validate_header_names(obj"),
        "create_http_integration.rs no longer calls validate_header_names — \
         agents can store Authorization/Cookie/Host headers in cleartext config."
    );
}

/// Source guard: same forbidden-header gate on update, closing the create-only loophole.
#[test]
fn update_http_integration_validates_header_names() {
    let src = include_str!("../../src/tools/update_http_integration.rs");
    assert!(
        src.contains("ssrf_guard::validate_header_names(obj"),
        "update_http_integration.rs no longer calls validate_header_names — \
         agents can smuggle forbidden headers into stored config via update."
    );
}

/// Source guard: `http_integration::exec` must use `Policy::none()` — the
/// default follows up to 10 redirects, silently bypassing the SSRF check.
#[test]
fn http_integration_uses_no_redirect_policy() {
    let src = include_str!("../../src/tools/http_integration.rs");
    assert!(
        src.contains("redirect::Policy::none()") || src.contains("Policy::none()"),
        "http_integration.rs no longer uses Policy::none() — a 302 from a public URL \
         to a private destination will silently bypass the SSRF gate."
    );
    assert!(
        src.contains("validate_url_resolving"),
        "http_integration.rs no longer validates at runtime — pre-existing \
         private-URL integrations (created before the create-time gate) would \
         silently fire requests."
    );
    assert!(
        src.contains("pin_resolution"),
        "http_integration.rs no longer pins the connection to the addresses it \
         validated — reqwest re-resolves, so a rebinding host could land the \
         request on an address the guard never checked."
    );
}
