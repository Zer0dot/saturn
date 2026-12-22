//! PAT auth surface: store/validate, mode toggle, forget, and status fields.

use super::github_kit::*;
use crate::common::*;
use axum::http::{Method, StatusCode};
use saturn::db;
use saturn::events::SystemEvent;
use serde_json::{json, Value};

const PAT: &str = "/api/v1/auth/github/pat";
const MODE: &str = "/api/v1/auth/github/mode";

async fn mount_user_probe(gh: &Gh, status: u16, body: Value) {
    mount(&gh.mock, "GET", "/user", status, body).await;
}

fn octocat() -> Value {
    json!({ "login": "octocat", "id": 7 })
}

async fn seed_pat(pool: &sqlx::SqlitePool, token: &str) {
    let enc = saturn::credentials::encrypt(&test_credential_key(), token);
    db::save_github_pat(pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn set_pat_validates_stores_encrypted_and_activates() {
    let gh = Gh::new(pat_only).await;
    mount_user_probe(&gh, 200, octocat()).await;
    let mut events = gh.events.subscribe();

    let token = json!({ "token": "ghp_secret_token" });
    let body = gh.alice.put(PAT, token).await.ok();
    assert_eq!(body["login"], "octocat");
    let row = db::get_github_pat(&gh.pool).await.unwrap().unwrap();
    assert!(row.active, "saving a PAT activates PAT auth");
    assert_eq!(row.login, "octocat");
    assert_eq!(row.user_id, Some(7));
    assert_ne!(row.enc_token, b"ghp_secret_token");
    let plain = saturn::credentials::decrypt(&test_credential_key(), &row.enc_token).unwrap();
    assert_eq!(plain, "ghp_secret_token");
    match events.try_recv().expect("pat_updated event emitted") {
        SystemEvent::GithubPatUpdated { login, .. } => assert_eq!(login, "octocat"),
        other => panic!("expected GithubPatUpdated, got {other:?}"),
    }

    let status = gh.status(false).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_configured"], true);
    assert_eq!(status["pat_login"], "octocat");
    assert_eq!(status["pat_invalid"], false);
    assert_eq!(status["pat_key_error"], false);
}

/// A token GitHub rejects or cannot check, an empty token, an unknown mode
/// and PAT mode with no PAT all store nothing.
#[tokio::test]
async fn pat_writes_rejected_store_nothing() {
    let bad_credentials = Some((401, json!({ "message": "Bad credentials" })));
    let unreachable = Some((500, json!({})));
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    let rows = [
        (
            bad_credentials,
            PAT,
            json!({ "token": "ghp_expired" }),
            unprocessable,
            Some("pat_invalid"),
        ),
        (
            unreachable,
            PAT,
            json!({ "token": "ghp_whatever" }),
            StatusCode::BAD_GATEWAY,
            None,
        ),
        (
            None,
            PAT,
            json!({ "token": "   " }),
            unprocessable,
            Some("pat_empty"),
        ),
        (
            None,
            MODE,
            json!({ "mode": "pat" }),
            StatusCode::CONFLICT,
            Some("no_pat"),
        ),
        (None, MODE, json!({ "mode": "oauth" }), unprocessable, None),
    ];
    for (probe, uri, body, status, code) in rows {
        let gh = Gh::new(pat_only).await;
        if let Some((probe_status, probe_body)) = probe {
            mount_user_probe(&gh, probe_status, probe_body).await;
        }
        let method = if uri == PAT {
            Method::PUT
        } else {
            Method::POST
        };
        let label = format!("{method} {uri} {body}");
        let reply = gh.alice.call(method, uri, Some(body)).await;
        assert_eq!(reply.status, status, "{label}: {}", reply.text);
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{label}");
        }
        let stored = db::get_github_pat(&gh.pool).await.unwrap();
        assert!(stored.is_none(), "{label}");
    }
}

#[tokio::test]
async fn mode_toggles_between_app_and_pat_without_losing_the_token() {
    let gh = Gh::new(pat_only).await;
    mount_user_probe(&gh, 200, octocat()).await;
    seed_pat(&gh.pool, "ghp_x").await;

    gh.alice.post(MODE, json!({ "mode": "app" })).await.ok();
    let row = db::get_github_pat(&gh.pool).await.unwrap().unwrap();
    assert!(!row.active, "app mode deactivates but keeps the PAT");
    let status = gh.status(false).await;
    assert_eq!(status["auth_mode"], "app");
    assert_eq!(status["pat_configured"], true);
    assert_eq!(status["pat_login"], "octocat");

    gh.alice.post(MODE, json!({ "mode": "pat" })).await.ok();
    assert!(db::get_github_pat(&gh.pool).await.unwrap().unwrap().active);
}

#[tokio::test]
async fn delete_pat_clears_and_falls_back_to_app_mode() {
    let gh = Gh::new(pat_only).await;
    seed_pat(&gh.pool, "ghp_x").await;

    gh.alice.delete(PAT).await.ok();
    assert!(db::get_github_pat(&gh.pool).await.unwrap().is_none());
    let status = gh.status(false).await;
    assert_eq!(status["auth_mode"], "app");
    assert_eq!(status["pat_configured"], false);
    gh.alice.delete(PAT).await.is(StatusCode::CONFLICT);
}

/// A PAT encrypted under another instance's key fails closed.
#[tokio::test]
async fn status_flags_undecryptable_pat_as_key_error() {
    let gh = Gh::new(pat_only).await;
    let other = saturn::credentials::CredentialKey::from_secret("other-instance");
    let enc = saturn::credentials::encrypt(&other, "ghp_x");
    db::save_github_pat(&gh.pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();

    let status = gh.status(false).await;
    assert_eq!(status["auth_mode"], "pat");
    assert_eq!(status["pat_key_error"], true);
    assert_eq!(status["pat_invalid"], false);
}

/// A refreshed probe: a definitive 401 flags but never auto-clears (the
/// replacement is explicit), a rename is stored, and an unreachable GitHub
/// serves the last-known login as stale.
#[tokio::test]
async fn status_probe_follows_github() {
    let rows = [
        (
            401,
            json!({ "message": "Bad credentials" }),
            json!({ "auth_mode": "pat", "pat_invalid": true }),
            "octocat",
        ),
        (
            200,
            json!({ "login": "renamed-cat", "id": 7 }),
            json!({ "pat_login": "renamed-cat" }),
            "renamed-cat",
        ),
        (
            500,
            json!({}),
            json!({
                "auth_mode": "pat",
                "pat_stale": true,
                "pat_invalid": false,
                "pat_login": "octocat",
            }),
            "octocat",
        ),
    ];
    for (probe_status, probe_body, expected, stored_login) in rows {
        let gh = Gh::new(pat_only).await;
        mount_user_probe(&gh, probe_status, probe_body).await;
        seed_pat(&gh.pool, "ghp_x").await;

        let status = gh.status(true).await;
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(&status[field], value, "probe {probe_status}: {field}");
        }
        let row = db::get_github_pat(&gh.pool).await.unwrap();
        let login = row.expect("PAT row kept").login;
        assert_eq!(login, stored_login, "probe {probe_status}");
    }
}

/// An active PAT short-circuits `request_github_repo`; an inactive one
/// falls through to the App flow, which has no installation.
#[tokio::test]
async fn request_github_repo_short_circuits_only_under_an_active_pat() {
    let gh = Gh::new(pat_only).await;
    seed_pat(&gh.pool, "ghp_x").await;
    let ask = || {
        let args = json!({ "repo": "acme/x" });
        exec_tool(&gh.pool, "agent-1", "request_github_repo", args)
    };

    let granted = ask().await.ok();
    assert_eq!(granted["status"], "already_accessible");
    let note = granted["note"].as_str().unwrap();
    assert!(note.contains("personal access token"), "{note}");

    db::set_github_pat_active(&gh.pool, false).await.unwrap();
    let error = ask().await.err();
    assert!(error.contains("No GitHub App is connected"), "got: {error}");
}
