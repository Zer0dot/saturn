//! Drives the real `handle_callback_response`: answering a
//! `watcher_credential` callback must store the value encrypted under
//! `watcher:<id>:<ENV>` and append a `credential_refs` entry carrying both
//! that name and the credential's stable id (`source_credential_id`).

use crate::common::{create_test_agent, test_credential_key, Api};
use crate::support::{answer, credential_ask, integration, user_id};
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use serde_json::json;

#[tokio::test]
async fn watcher_credential_callback_persists_source_credential_id() {
    let (api, pool) = Api::authed().await;
    let user = user_id(&pool, "test_user").await;
    let agent = create_test_agent(&pool, "Asker", None).await;
    let config = json!({
        "poll_command": "true",
        "interval_seconds": 60,
        "on_fire_message": "x",
        "timeout_seconds": 60,
        "enabled": true,
        "credential_refs": []
    });
    let watcher = integration(&pool, "watcher", "telegram-watcher", &config, &agent.id).await;
    // The env var name sits between the first backtick pair.
    let cb = credential_ask(
        &pool,
        &agent.id,
        Some(&user),
        "Provide the value for `TELEGRAM_BOT_TOKEN`",
        Some("watcher_credential"),
        Some(&watcher.id),
    )
    .await;

    answer(&api, &agent.id, &cb.id, "the-token").await;

    let loaded = db::get_integration(&pool, &watcher.id)
        .await
        .unwrap()
        .unwrap();
    let parsed: WatcherConfig = serde_json::from_value(loaded.config).unwrap();
    assert_eq!(
        parsed.credential_refs.len(),
        1,
        "handler appends exactly one ref"
    );
    let appended = &parsed.credential_refs[0];
    assert_eq!(appended.name, "TELEGRAM_BOT_TOKEN");
    assert!(
        appended.source_credential_id.is_some(),
        "real handler must persist source_credential_id, not just the name"
    );
    let name = format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id);
    assert_eq!(appended.source_credential_name, name);
    let stored = db::get_credential_id_by_name(&pool, &name).await.unwrap();
    assert_eq!(
        appended.source_credential_id, stored,
        "persisted ref id must match the actually-stored credential"
    );
    let blob = db::get_encrypted_credential_by_name(&pool, &name)
        .await
        .unwrap()
        .expect("credential must be stored");
    let plaintext = saturn::credentials::decrypt(&test_credential_key(), &blob).unwrap();
    assert_eq!(plaintext, "the-token");
}
