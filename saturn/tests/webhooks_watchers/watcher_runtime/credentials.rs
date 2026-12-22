use crate::common::{create_test_agent, test_pool, WAIT_DEADLINE};
use crate::support::*;
use saturn::api::integrations::WatcherConfig;
use saturn::db;
use saturn::events::SystemEvent;

const PRINT_GITHUB_ENV: &str = "printf '%s|%s|%s|%s|%s|%s' \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \
    \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"";

fn fire_body(cfg: WatcherConfig) -> WatcherConfig {
    WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        ..cfg
    }
}

#[tokio::test]
async fn legacy_home_or_path_credential_ref_fails_clearly_before_spawn() {
    for reserved in ["HOME", "PATH"] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "watcher-target", None).await;
        let cfg = WatcherConfig {
            persistent: true,
            credential_refs: vec![cred_ref(reserved, None, "legacy:missing")],
            ..watcher_cfg("echo must-not-run")
        };
        let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

        WatcherRig::new().tick(&pool).await;
        let post = wait_watcher(&pool, &id, |c| c.last_polled_at.is_some()).await;

        assert_eq!(post.last_poll_outcome.as_deref(), Some("credential_error"));
        assert_eq!(post.consecutive_errors, 1);
        let error = post.last_errors.last().expect("reserved-name error");
        assert!(error.contains(reserved), "reserved name omitted: {error}");
        assert!(error.contains("reserved"), "unclear error: {error}");
        assert!(
            inbox(&pool, &agent.id).await.is_empty(),
            "fails before the command fires"
        );
    }
}

/// Resolution is id first, then name: a real id beats a wrong name, and a
/// stale id falls back to the name without counting an error.
#[tokio::test]
async fn credential_refs_resolve_by_id_then_name_and_inject_into_poll_env() {
    let reused = "mcp:fake-mcp-id:REUSED_TOKEN";
    for (why, stored, env, id, source, plaintext) in [
        (
            "reused mcp credential",
            reused,
            "REUSED_TOKEN",
            None,
            reused,
            "hunter2-but-from-the-vault",
        ),
        (
            "id over wrong name",
            "watcher:w:TOKEN",
            "TOKEN",
            Some("{stored}"),
            "deliberately-wrong-name",
            "resolved-by-id-not-name",
        ),
        (
            "stale id falls back",
            "watcher:w:TOKEN",
            "TOKEN",
            Some("stale-id-no-longer-exists"),
            "watcher:w:TOKEN",
            "resolved-by-name-fallback",
        ),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "watcher-target", None).await;
        let user = db::create_user(&pool, "alice").await.unwrap();
        let stored_id = seed_credential(&pool, &user.id, stored, plaintext).await;
        let id = id.map(|id| id.replace("{stored}", &stored_id));
        let cfg = WatcherConfig {
            credential_refs: vec![cred_ref(env, id.as_deref(), source)],
            ..fire_body(watcher_cfg(format!("echo \"got=${env}\"")))
        };
        let watcher = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

        WatcherRig::new().tick(&pool).await;
        let inbox = wait_inbox(&pool, &agent.id, 1).await;

        assert_eq!(inbox.len(), 1, "{why}");
        assert!(
            inbox[0].payload.contains(&format!("got={plaintext}")),
            "{why}: {}",
            inbox[0].payload
        );
        assert!(
            integration_row(&pool, &watcher)
                .await
                .last_fire_at
                .is_some(),
            "{why}"
        );
        assert_eq!(
            fetch_config(&pool, &watcher).await.consecutive_errors,
            0,
            "{why}"
        );
    }
}

#[tokio::test]
async fn missing_referenced_credential_surfaces_clear_error() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        credential_refs: vec![cred_ref("TOKEN", None, "mcp:gone-integration:GONE_VAR")],
        ..watcher_cfg("echo never-runs")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;

    WatcherRig::new().tick(&pool).await;
    let post = wait_watcher(&pool, &id, |c| !c.last_errors.is_empty()).await;

    assert!(inbox(&pool, &agent.id).await.is_empty(), "never fires");
    assert_eq!(integration_row(&pool, &id).await.last_fire_at, None);
    assert_eq!(post.consecutive_errors, 1);
    let error = &post.last_errors[0];
    assert!(
        error.contains("not found") || error.contains("decrypt"),
        "{error}"
    );
    assert!(error.contains("TOKEN"), "names the env var: {error}");
}

/// The owner's private delivery keeps the inherited GitHub token raw; every
/// persisted or published copy is scrubbed.
#[tokio::test]
async fn watcher_shell_inherits_github_auth_and_scrubs_diagnostics() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let token = "watcher-github-token";
    seed_github_pat(&pool, token, "watcher-bot").await;
    let id = make_watcher(
        &pool,
        &agent.id,
        &fire_body(watcher_cfg(PRINT_GITHUB_ENV)),
        0,
    )
    .await;
    let rig = WatcherRig::new();
    let mut rx = rig.events.subscribe();

    rig.tick(&pool).await;
    let persisted = wait_watcher(&pool, &id, |c| {
        c.last_poll_outcome.as_deref() == Some("fired")
    })
    .await;
    let inbox = wait_inbox(&pool, &agent.id, 1).await;

    let noreply = "42+watcher-bot@users.noreply.github.com";
    let raw = format!("{token}|{token}|watcher-bot|{noreply}|watcher-bot|{noreply}");
    assert!(inbox[0].payload.contains(&raw), "owner delivery is raw");
    let diagnostic = persisted
        .last_poll_output
        .expect("fire stores diagnostic output");
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(token));
    let event = tokio::time::timeout(WAIT_DEADLINE, rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::MessageSent { payload, .. } = event else {
        panic!("expected MessageSent first, got {event:?}");
    };
    assert!(payload.contains("[REDACTED:GH_TOKEN]"));
    assert!(
        !payload.contains(token),
        "public event leaked inherited token"
    );
}

#[tokio::test]
async fn watcher_shell_error_scrubs_inherited_token_from_every_diagnostic() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let token = "watcher-error-github-token";
    seed_github_pat(&pool, token, "watcher-bot").await;
    let cfg = WatcherConfig {
        on_fire_message: "must not fire: {stdout}".into(),
        persistent: true,
        ..watcher_cfg("printf '%s' \"$GH_TOKEN\" >&2; exit 7")
    };
    let id = make_watcher(&pool, &agent.id, &cfg, 0).await;

    WatcherRig::new().tick(&pool).await;
    let persisted = wait_watcher(&pool, &id, |c| {
        c.last_poll_outcome.as_deref() == Some("error") && !c.last_errors.is_empty()
    })
    .await;

    let output = persisted
        .last_poll_output
        .expect("error stores diagnostics");
    assert!(output.contains("[REDACTED:GH_TOKEN]"));
    assert!(!output.contains(token));
    let errors = &persisted.last_errors;
    assert!(
        errors.iter().any(|e| e.contains("[REDACTED:GH_TOKEN]")),
        "{errors:?}"
    );
    assert!(errors.iter().all(|e| !e.contains(token)), "{errors:?}");
    assert!(inbox(&pool, &agent.id).await.is_empty());
}

#[tokio::test]
async fn watcher_shell_without_github_auth_injects_no_github_vars() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let probe =
        "test -z \"${GH_TOKEN+x}\" && test -z \"${GITHUB_TOKEN+x}\" && printf no-github-auth";
    let id = make_watcher(&pool, &agent.id, &fire_body(watcher_cfg(probe)), 0).await;

    WatcherRig::new().tick(&pool).await;
    let post = wait_watcher(&pool, &id, |c| c.last_polled_at.is_some()).await;

    let inbox = inbox(&pool, &agent.id).await;
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].payload.contains("no-github-auth"));
    assert_eq!(post.last_poll_outcome.as_deref(), Some("fired"));
}

#[tokio::test]
async fn explicit_github_and_git_credential_refs_win_all_six_collisions() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let user = db::create_user(&pool, "owner").await.unwrap();
    seed_github_pat(&pool, "inherited-github-token", "inherited-bot").await;
    let mut credential_refs = Vec::new();
    for (name, value) in [
        ("GH_TOKEN", "explicit-gh-token"),
        ("GITHUB_TOKEN", "explicit-github-token"),
        ("GIT_AUTHOR_NAME", "explicit-author"),
        ("GIT_AUTHOR_EMAIL", "explicit-author@example.test"),
        ("GIT_COMMITTER_NAME", "explicit-committer"),
        ("GIT_COMMITTER_EMAIL", "explicit-committer@example.test"),
    ] {
        let source = format!("watcher:precedence:{name}");
        let id = seed_credential(&pool, &user.id, &source, value).await;
        credential_refs.push(cred_ref(name, Some(&id), &source));
    }
    let cfg = WatcherConfig {
        on_fire_message: "result={stdout}".into(),
        persistent: true,
        credential_refs,
        ..watcher_cfg(PRINT_GITHUB_ENV)
    };
    make_watcher(&pool, &agent.id, &cfg, 0).await;
    let rig = WatcherRig::new();
    let mut rx = rig.events.subscribe();

    rig.tick(&pool).await;
    wait_events(&mut rx, |seen| {
        seen.iter().any(
            |e| matches!(e, SystemEvent::TriggerFired { agent_id, .. } if agent_id == &agent.id),
        )
    })
    .await;

    let inbox = inbox(&pool, &agent.id).await;
    assert_eq!(inbox.len(), 1);
    let payload = &inbox[0].payload;
    assert!(payload.contains(
        "explicit-gh-token|explicit-github-token|explicit-author|explicit-author@example.test|explicit-committer|explicit-committer@example.test"
    ), "{payload}");
    assert!(!payload.contains("inherited-github-token"));
    assert!(!payload.contains("inherited-bot"));
}

#[tokio::test]
async fn either_explicit_github_token_alias_suppresses_both_inherited_aliases() {
    for (explicit_name, explicit_value, expected) in [
        ("GH_TOKEN", "explicit-gh", "explicit-gh|absent"),
        ("GITHUB_TOKEN", "explicit-github", "absent|explicit-github"),
    ] {
        let pool = test_pool().await;
        let agent = create_test_agent(&pool, "watcher-target", None).await;
        let user = db::create_user(&pool, "owner").await.unwrap();
        seed_github_pat(&pool, "inherited-github-token", "inherited-bot").await;
        let source = format!("watcher:alias:{explicit_name}");
        let id = seed_credential(&pool, &user.id, &source, explicit_value).await;
        let cfg = WatcherConfig {
            on_fire_message: "result={stdout}".into(),
            persistent: true,
            credential_refs: vec![cred_ref(explicit_name, Some(&id), &source)],
            ..watcher_cfg("printf '%s|%s' \"${GH_TOKEN-absent}\" \"${GITHUB_TOKEN-absent}\"")
        };
        make_watcher(&pool, &agent.id, &cfg, 0).await;

        WatcherRig::new().tick(&pool).await;
        let inbox = wait_inbox(&pool, &agent.id, 1).await;

        assert_eq!(inbox.len(), 1);
        assert!(
            inbox[0].payload.contains(expected),
            "{explicit_name}: {}",
            inbox[0].payload
        );
        assert!(!inbox[0].payload.contains("inherited-github-token"));
    }
}

#[tokio::test]
async fn ephemeral_inherited_token_is_raw_private_and_redacted_on_every_public_cut() {
    let pool = test_pool().await;
    let agent = create_test_agent(&pool, "watcher-target", None).await;
    let secret_prefix = "distinct-inherited-prefix";
    let secret_suffix = "distinct-inherited-suffix";
    let token = format!("{secret_prefix}{}{secret_suffix}", "s".repeat(512));
    seed_github_pat(&pool, &token, "watcher-bot").await;
    let padding = "x".repeat(4096 - token.len() - secret_prefix.len() / 2);
    let cfg = WatcherConfig {
        on_fire_message: "result={stdout}".into(),
        ..watcher_cfg(format!(
            "printf '%s%s%s' \"$GH_TOKEN\" '{padding}' \"$GH_TOKEN\""
        ))
    };
    let id = make_watcher(&pool, &agent.id, &cfg, 0).await;
    let rig = WatcherRig::new();
    let mut rx = rig.events.subscribe();

    rig.tick(&pool).await;
    let events = wait_events(&mut rx, |seen| {
        seen.iter().any(|e| {
            matches!(e, SystemEvent::TriggerFired { integration_id, .. } if integration_id == &id)
        })
    })
    .await;

    let mut fork_id = None;
    let mut public_payloads = Vec::new();
    for event in events {
        match event {
            SystemEvent::MessageSent { payload, .. } => public_payloads.push(payload),
            SystemEvent::WatcherFireForked {
                fork_id: forked,
                message,
                ..
            } => {
                fork_id = Some(forked);
                public_payloads.push(message);
            }
            SystemEvent::TriggerFired {
                message_preview, ..
            } => public_payloads.push(message_preview),
            _ => {}
        }
    }
    assert_eq!(public_payloads.len(), 3);
    for payload in &public_payloads {
        assert!(!payload.contains(&token));
        assert!(!payload.contains(secret_prefix));
        assert!(!payload.contains(secret_suffix));
    }
    assert!(public_payloads
        .iter()
        .any(|p| p.contains("[REDACTED:GH_TOKEN]")));

    let private = inbox(&pool, &fork_id.expect("watcher fork id")).await;
    assert_eq!(private.len(), 1);
    assert!(private[0].payload.contains(&token));
    assert!(private[0].payload.contains(secret_prefix));
    let diagnostic = fetch_config(&pool, &id).await.last_poll_output.unwrap();
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(&token));
    assert!(!diagnostic.contains(secret_prefix));
    assert!(!diagnostic.contains(secret_suffix));
}
