//! Watcher and webhook fixtures shared by this binary's modules.

use crate::common::{test_credential_key, wait_for, WAIT_DEADLINE};
use saturn::api::integrations::{CredentialRef, WatcherConfig};
use saturn::config::Config;
use saturn::credentials::{self, CredentialKey};
use saturn::db::{self, Integration, Message};
use saturn::events::SystemEvent;
use saturn::interrupt::InterruptCause;
use saturn::tools::sandbox::SandboxPolicy;
use saturn::watcher::WatcherRuntime;
use serde::Serialize;
use sqlx::SqlitePool;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{broadcast, watch};

/// Shell-mode watcher: 30 s interval, 5 s timeout, ephemeral delivery.
pub fn watcher_cfg(poll_command: impl Into<String>) -> WatcherConfig {
    WatcherConfig {
        poll_command: poll_command.into(),
        interval_seconds: 30,
        on_fire_message: "fired".into(),
        timeout_seconds: 5,
        description: None,
        persistent: false,
        priority: false,
        enabled: true,
        last_polled_at: None,
        consecutive_errors: 0,
        last_errors: vec![],
        last_errors_version: 1,
        credential_refs: vec![],
        last_poll_outcome: None,
        last_poll_output: None,
        last_poll_duration_ms: None,
        http_poll: None,
    }
}

/// Lets polls reach wiremock's loopback bind for this whole binary, so no
/// SSRF-rejection test may live in it.
pub fn allow_loopback_ssrf() {
    std::env::set_var("SATURN_TEST_ALLOW_LOOPBACK_SSRF", "1");
}

/// http_poll watcher firing its `post_process` output verbatim.
pub fn http_watcher(http_poll: serde_json::Value) -> WatcherConfig {
    WatcherConfig {
        on_fire_message: "{stdout}".into(),
        http_poll: Some(serde_json::from_value(http_poll).unwrap()),
        ..watcher_cfg("")
    }
}

/// A `kind` integration created by agent `creator` and attached to `attach`.
pub async fn seed_integration(
    pool: &SqlitePool,
    kind: &str,
    title: &str,
    config: &impl Serialize,
    creator: &str,
    attach: &[&str],
) -> Integration {
    let config = serde_json::to_string(config).unwrap();
    let integration = db::create_integration(
        pool,
        kind,
        kind,
        title,
        &config,
        true,
        "self_only",
        "agent",
        creator,
    )
    .await
    .expect("create integration");
    for agent_id in attach {
        db::create_agent_integration(pool, agent_id, &integration.id)
            .await
            .expect("attach integration");
    }
    integration
}

/// `test-watcher`, created by and attached to `agent_id`, due at `next_fire_at`.
pub async fn make_watcher(
    pool: &SqlitePool,
    agent_id: &str,
    cfg: &WatcherConfig,
    next_fire_at: i64,
) -> String {
    let watcher =
        seed_integration(pool, "watcher", "test-watcher", cfg, agent_id, &[agent_id]).await;
    db::set_integration_next_fire_at(pool, &watcher.id, next_fire_at)
        .await
        .unwrap();
    watcher.id
}

pub async fn integration_row(pool: &SqlitePool, id: &str) -> Integration {
    db::get_integration(pool, id)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no integration {id}"))
}

pub async fn fetch_config(pool: &SqlitePool, id: &str) -> WatcherConfig {
    serde_json::from_value(integration_row(pool, id).await.config).expect("WatcherConfig")
}

/// Every message sent to `agent_id`, processed ones included.
pub async fn inbox(pool: &SqlitePool, agent_id: &str) -> Vec<Message> {
    db::get_agent_inbox(pool, agent_id, true).await.unwrap()
}

/// [`inbox`] once it holds at least `min` messages.
pub async fn wait_inbox(pool: &SqlitePool, agent_id: &str, min: usize) -> Vec<Message> {
    wait_for("inbox delivery", WAIT_DEADLINE, || async {
        let messages = inbox(pool, agent_id).await;
        (messages.len() >= min).then_some(messages)
    })
    .await
}

/// The watcher's config once `done` accepts it.
pub async fn wait_watcher(
    pool: &SqlitePool,
    id: &str,
    done: impl Fn(&WatcherConfig) -> bool,
) -> WatcherConfig {
    wait_for("watcher state", WAIT_DEADLINE, || async {
        let cfg = fetch_config(pool, id).await;
        done(&cfg).then_some(cfg)
    })
    .await
}

/// A system-sent message (the type watcher fires use) in `to`'s inbox.
pub async fn system_message(pool: &SqlitePool, to: &str, payload: &str) -> Message {
    let message = db::NewMessage {
        msg_type: db::MessageType::System,
        ..db::NewMessage::new(&db::MessageSender::System, to, payload)
    };
    db::create_message(pool, message)
        .await
        .expect("create message")
}

/// Ids of `parent_id`'s ephemeral forks.
pub async fn forks_of(pool: &SqlitePool, parent_id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM agents WHERE ephemeral_parent_id = ?")
        .bind(parent_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Events from `rx` until `done` accepts everything received so far.
pub async fn wait_events(
    rx: &mut broadcast::Receiver<SystemEvent>,
    mut done: impl FnMut(&[SystemEvent]) -> bool,
) -> Vec<SystemEvent> {
    let mut seen = Vec::new();
    let received = tokio::time::timeout(WAIT_DEADLINE, async {
        while !done(&seen) {
            seen.push(rx.recv().await.expect("event channel open"));
        }
    })
    .await;
    assert!(received.is_ok(), "events incomplete: {seen:?}");
    seen
}

/// Credential `name` owned by `user_id`, sealed with the test key; returns its id.
pub async fn seed_credential(
    pool: &SqlitePool,
    user_id: &str,
    name: &str,
    plaintext: &str,
) -> String {
    let sealed = credentials::encrypt(&test_credential_key(), plaintext);
    db::create_credential(pool, user_id, name, sealed)
        .await
        .expect("create credential")
        .id
}

pub fn cred_ref(env: &str, id: Option<&str>, source_name: &str) -> CredentialRef {
    CredentialRef {
        name: env.into(),
        source_credential_id: id.map(Into::into),
        source_credential_name: source_name.into(),
    }
}

/// Active GitHub PAT of `login` (GitHub user id 42), inherited by watcher shells.
pub async fn seed_github_pat(pool: &SqlitePool, token: &str, login: &str) {
    let sealed = credentials::encrypt(&test_credential_key(), token);
    db::save_github_pat(pool, &sealed, login, Some(42), None)
        .await
        .expect("save GitHub PAT");
}

/// `WatcherRuntime` whose polls run as bare `sh -c` with the sandbox off.
pub struct WatcherRig {
    pub runtime: WatcherRuntime,
    pub events: broadcast::Sender<SystemEvent>,
    interrupts: saturn::InterruptMap,
    config: Arc<Config>,
    sandbox: Arc<SandboxPolicy>,
    key: Arc<CredentialKey>,
}

impl WatcherRig {
    /// Workspaces off: polls run in the process cwd without Landlock.
    pub fn new() -> Self {
        let mut config = Config::default();
        config.workspace.enabled = false;
        Self::with_config(config)
    }

    /// Per-agent workspaces under `root`; agent directories start unprovisioned.
    pub fn with_workspace(root: &Path) -> Self {
        let mut config = Config::default();
        config.workspace.enabled = true;
        config.workspace.root = root.to_string_lossy().into_owned();
        Self::with_config(config)
    }

    fn with_config(config: Config) -> Self {
        Self {
            runtime: WatcherRuntime::new(),
            events: broadcast::channel(256).0,
            interrupts: Default::default(),
            config: Arc::new(config),
            sandbox: Arc::new(SandboxPolicy {
                enabled: false,
                allowed_roots: Vec::new(),
            }),
            key: test_credential_key(),
        }
    }

    /// Runs one dispatcher tick; returns the polls it spawned.
    pub async fn tick(&self, pool: &SqlitePool) -> usize {
        self.runtime
            .tick(
                pool,
                &self.events,
                &self.config,
                &self.sandbox,
                &self.key,
                &self.interrupts,
            )
            .await
            .expect("tick")
    }

    /// Marks `agent_id` mid-turn; the receiver sees any interrupt it is sent.
    pub fn interrupt_probe(&self, agent_id: &str) -> watch::Receiver<Option<InterruptCause>> {
        let (tx, rx) = watch::channel(None);
        let mut interrupts = self.interrupts.lock().unwrap();
        interrupts.insert(agent_id.to_string(), tx.into());
        rx
    }
}
