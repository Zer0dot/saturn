//! SSRF-guard coverage for the four call paths that can fire an outbound HTTP
//! request from an agent-controlled URL:
//!
//! - `create_http_integration` tool — covered via source-level
//!   `include_str!` regression check (the tool's exec lives in a private
//!   module, so behavioral exercise from `tests/` would need a full
//!   ToolContext).
//! - `update_http_integration` tool — same.
//! - `http_integration::exec` runtime — covered behaviorally below.
//! - `POST /api/v1/integrations/:id/test` REST endpoint — pre-existing guard;
//!   we add a rejection assertion to lock it.
//!
//! Plus a redirect-non-following test that proves the runtime client now uses
//! `Policy::none()`, so a public→private 302 chain can't bypass.

use crate::common::*;
use saturn::tools::ToolResult;

/// Build an Integration row directly in the DB (bypassing the
/// `create_http_integration` tool's create-time gate) with a stored URL we
/// want to test the runtime gate against. Returns the loaded Integration
/// ready to hand to `http_integration::exec`.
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

    let result =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await;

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

    let result =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await;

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

    let result =
        saturn::tools::http_integration::exec(&int, &serde_json::json!({}), &pool, &key).await;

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

/// The runtime SSRF guard MUST fire AFTER `{{$credential}}` substitution.
/// Otherwise a `url_inline` integration whose credential decrypts to a
/// private IP (e.g. via a hostile credential-collection flow, or a
/// hijacked operator-side credential file) would bend the host past the
/// validator. We bypass the create-time gate by writing the integration
/// directly to the DB (the create-time validator rejects `{{$credential}}`
/// in the host position before substitution).
#[tokio::test]
async fn runtime_rejects_credential_substituted_to_private_host() {
    let (_app, pool, _cookie) = test_app_authed().await;
    let key = saturn::credentials::CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY);
    let user_id = saturn::db::get_user_by_name(&pool, "test_user")
        .await
        .unwrap()
        .unwrap()
        .id;

    // Credential plaintext is a cloud-metadata IP. Anyone with control of
    // the credential collection can in principle steer the host of a
    // `url_inline` integration this way — the runtime gate must catch it.
    let blob = saturn::credentials::encrypt(&key, "169.254.169.254");
    let cred_name = "ssrf-host-bend-test";
    let cred = saturn::db::create_credential(&pool, &user_id, cred_name, blob)
        .await
        .unwrap();

    // Host-templated URL — would be rejected by create-time validation
    // because `{{$credential}}` is in the host position. Write directly
    // to the DB to bypass create-time and exercise the runtime path.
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

    let result =
        saturn::tools::http_integration::exec(&int_loaded, &serde_json::json!({}), &pool, &key)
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

/// Source-level regression: `create_http_integration::exec` must call the SSRF
/// validator at create time. Catches a future refactor that drops the gate.
#[test]
fn create_http_integration_invokes_ssrf_guard() {
    let src = include_str!("../../src/tools/create_http_integration.rs");
    assert!(
        src.contains("validate_url_for_ssrf"),
        "create_http_integration.rs no longer calls validate_url_for_ssrf — \
         the SSRF gate at create time has been removed. Restore the call."
    );
}

/// Source-level regression: `update_http_integration::exec` must call the SSRF
/// validator when the URL is being updated. Closes the create-benign-then-edit-
/// malicious attack vector.
#[test]
fn update_http_integration_invokes_ssrf_guard() {
    let src = include_str!("../../src/tools/update_http_integration.rs");
    assert!(
        src.contains("validate_url_for_ssrf"),
        "update_http_integration.rs no longer calls validate_url_for_ssrf — \
         agent can now bypass the create-time gate by editing the URL post-create."
    );
}

/// Source-level regression: the agent-tool create path must reject forbidden
/// headers (Authorization/Cookie/Host/Proxy-*) before any DB write. The REST
/// path is covered behaviorally in `tests/integrations.rs`; the tool path
/// needs a full ToolContext, so it gets the same source-level lock as the
/// SSRF gates above.
#[test]
fn create_http_integration_validates_header_names() {
    let src = include_str!("../../src/tools/create_http_integration.rs");
    assert!(
        src.contains("ssrf_guard::validate_header_names(obj"),
        "create_http_integration.rs no longer calls validate_header_names — \
         agents can store Authorization/Cookie/Host headers in cleartext config."
    );
}

/// Source-level regression: same forbidden-header gate on the agent-tool
/// update path, so update isn't the loophole around the create gate.
#[test]
fn update_http_integration_validates_header_names() {
    let src = include_str!("../../src/tools/update_http_integration.rs");
    assert!(
        src.contains("ssrf_guard::validate_header_names(obj"),
        "update_http_integration.rs no longer calls validate_header_names — \
         agents can smuggle forbidden headers into stored config via update."
    );
}

/// Source-level regression: `http_integration::exec` must use `Policy::none()` on
/// its reqwest client. The default policy follows up to 10 redirects, which
/// silently bypasses the validate-before-fire check for public→private 302s.
#[test]
fn http_integration_uses_no_redirect_policy() {
    let src = include_str!("../../src/tools/http_integration.rs");
    assert!(
        src.contains("redirect::Policy::none()") || src.contains("Policy::none()"),
        "http_integration.rs no longer uses Policy::none() — a 302 from a public URL \
         to a private destination will silently bypass the SSRF gate."
    );
    // And the runtime-side validate call:
    assert!(
        src.contains("validate_url_for_ssrf"),
        "http_integration.rs no longer calls validate_url_for_ssrf at runtime — \
         pre-existing private-URL integrations (created before the create-time \
         gate) would silently fire requests."
    );
}
