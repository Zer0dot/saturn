//! Seeds and runs `kind=http` integration rows for this binary.

use saturn::credentials::{self, CredentialKey};
use saturn::db::{self, Integration};
use saturn::tools::ToolResult;
use serde_json::{json, Value};
use sqlx::SqlitePool;

pub fn key() -> CredentialKey {
    CredentialKey::from_secret(crate::common::TEST_CREDENTIAL_KEY)
}

/// Lets wiremock on loopback past the SSRF guard. Process-global: only
/// binaries with no guard-rejection test may call it.
pub fn allow_loopback() {
    // SAFETY: this binary only ever sets the bypass, never unsets it.
    unsafe { std::env::set_var(saturn::tools::ssrf_guard::TEST_BYPASS_ENV, "1") };
}

pub async fn user(pool: &SqlitePool, name: &str) -> String {
    db::create_or_get_user_by_name(pool, name).await.unwrap().id
}

/// Credential `name` of `user_id`, encrypted under [`key`]; returns its id.
pub async fn credential(pool: &SqlitePool, user_id: &str, name: &str, secret: &str) -> String {
    let blob = credentials::encrypt(&key(), secret);
    db::create_credential(pool, user_id, name, blob)
        .await
        .unwrap()
        .id
}

/// `kind=http` row created by `(created_by_kind, id)`; `overrides` replace
/// top-level keys of a no-auth POST config whose `tool_name` is `title`, and
/// a `null` override omits the key. `credential_status` defaults the way a
/// real create sets it: `n_a` without auth, else `missing`.
pub async fn http_row(
    pool: &SqlitePool,
    by: (&str, &str),
    title: &str,
    overrides: Value,
) -> Integration {
    let mut config = json!({
        "url": "https://example.test/api",
        "method": "POST",
        "headers": {},
        "body_schema": {},
        "auth_kind": "none",
        "tool_name": title,
        "tool_description": "test integration",
    });
    let fields = config.as_object_mut().unwrap();
    for (field, value) in overrides.as_object().unwrap() {
        match value {
            Value::Null => fields.remove(field),
            value => fields.insert(field.clone(), value.clone()),
        };
    }
    if !fields.contains_key("credential_status") {
        let status = if fields["auth_kind"] == "none" {
            "n_a"
        } else {
            "missing"
        };
        fields.insert("credential_status".into(), json!(status));
    }
    let config = config.to_string();
    db::create_integration(
        pool,
        "http",
        "http",
        title,
        &config,
        true,
        "self_only",
        by.0,
        by.1,
    )
    .await
    .unwrap()
}

pub async fn exec_http(pool: &SqlitePool, row: &Integration, args: Value) -> ToolResult {
    saturn::tools::http_integration::exec(row, &args, pool, "test-agent", &key()).await
}
