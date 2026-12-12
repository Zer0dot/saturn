use super::*;

#[tokio::test]
async fn legacy_home_or_path_credential_ref_fails_clearly_before_spawn() {
    use saturn::api::integrations::CredentialRef;

    for reserved in ["HOME", "PATH"] {
        let pool = crate::common::test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
        let cfg = WatcherConfig {
            persistent: true,
            credential_refs: vec![CredentialRef {
                name: reserved.into(),
                source_credential_id: None,
                source_credential_name: "legacy:missing".into(),
            }],
            ..shell_watcher("echo must-not-run".into())
        };
        let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
        let runtime = WatcherRuntime::new();
        let (events, _) = broadcast::channel(16);
        runtime
            .tick(
                &pool,
                &events,
                &watcher_test_config(),
                &disabled_sandbox(),
                &crate::common::test_credential_key(),
                &crate::common::empty_interrupt_map(),
            )
            .await
            .expect("tick");

        let pool_clone = pool.clone();
        let id = watcher_id.clone();
        wait_for_async(move || {
            let pool = pool_clone.clone();
            let id = id.clone();
            async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
        })
        .await;

        let post = fetch_config(&pool, &watcher_id).await;
        assert_eq!(post.last_poll_outcome.as_deref(), Some("credential_error"));
        assert_eq!(post.consecutive_errors, 1);
        let error = post.last_errors.last().expect("reserved-name error");
        assert!(error.contains(reserved), "reserved name omitted: {error}");
        assert!(error.contains("reserved"), "unclear error: {error}");
        assert!(
            db::get_agent_inbox(&pool, &agent.id, true)
                .await
                .expect("inbox")
                .is_empty(),
            "legacy conflict must fail before the command fires"
        );
    }
}

#[tokio::test]
async fn reused_credential_decrypts_and_injects_into_poll_env() {
    // End-to-end credential reuse: a watcher's credential_refs pointing at an
    // mcp:<id>:<var> credential must decrypt and inject the plaintext as an
    // env var into poll_command.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");

    // Stash a credential at a deterministic name, mimicking the MCP ask_user flow.
    let cred_key = crate::common::test_credential_key();
    let plaintext = "hunter2-but-from-the-vault";
    let cred_name = "mcp:fake-mcp-id:REUSED_TOKEN";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    saturn::db::create_credential(&pool, &user.id, cred_name, blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        credential_refs: vec![CredentialRef {
            name: "REUSED_TOKEN".into(),
            source_credential_id: None,
            source_credential_name: cred_name.into(),
        }],
        ..shell_watcher("echo \"got=$REUSED_TOKEN\"".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface decrypted reused credential; got: {}",
        inbox[0].payload
    );
    assert!(
        fetch_last_fire_at(&pool, &watcher_id).await.is_some(),
        "fire path on credential-reuse must update last_fire_at"
    );
}

#[tokio::test]
async fn watcher_shell_inherits_github_auth_and_scrubs_diagnostics() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let credential_key = crate::common::test_credential_key();
    let token = "watcher-github-token";
    let encrypted = saturn::credentials::encrypt(&credential_key, token);
    saturn::db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .expect("save active GitHub PAT");

    let cfg = WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        ..shell_watcher("printf '%s|%s|%s|%s|%s|%s' \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, mut events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &credential_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let watcher_id_for_wait = watcher_id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let agent_id = agent_id.clone();
        let watcher_id = watcher_id_for_wait.clone();
        async move {
            let finished = fetch_config(&pool, &watcher_id)
                .await
                .last_poll_outcome
                .as_deref()
                == Some("fired");
            let delivered = db::get_agent_inbox(&pool, &agent_id, true)
                .await
                .map(|messages| !messages.is_empty())
                .unwrap_or(false);
            finished && delivered
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(
        inbox[0].payload.contains(
            "watcher-github-token|watcher-github-token|watcher-bot|42+watcher-bot@users.noreply.github.com|watcher-bot|42+watcher-bot@users.noreply.github.com"
        ),
        "owner delivery preserves raw watcher stdout"
    );
    let persisted = fetch_config(&pool, &watcher_id).await;
    let diagnostic = persisted
        .last_poll_output
        .expect("fire stores diagnostic output");
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(token));

    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events_rx.recv())
        .await
        .expect("public MessageSent event")
        .expect("event channel open");
    match event {
        saturn::events::SystemEvent::MessageSent { payload, .. } => {
            assert!(payload.contains("[REDACTED:GH_TOKEN]"));
            assert!(
                !payload.contains(token),
                "public event leaked inherited token"
            );
        }
        other => panic!("expected MessageSent, got {other:?}"),
    }
}

#[tokio::test]
async fn watcher_shell_error_scrubs_inherited_token_from_every_diagnostic() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let credential_key = crate::common::test_credential_key();
    let token = "watcher-error-github-token";
    let encrypted = saturn::credentials::encrypt(&credential_key, token);
    saturn::db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .expect("save active GitHub PAT");
    let cfg = WatcherConfig {
        on_fire_message: "must not fire: {stdout}".into(),
        persistent: true,
        ..shell_watcher("printf '%s' \"$GH_TOKEN\" >&2; exit 7".into())
    };
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &credential_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move {
            let config = fetch_config(&pool, &id).await;
            config.last_poll_outcome.as_deref() == Some("error") && !config.last_errors.is_empty()
        }
    })
    .await;

    let persisted = fetch_config(&pool, &watcher_id).await;
    let output = persisted
        .last_poll_output
        .expect("error stores diagnostics");
    assert!(output.contains("[REDACTED:GH_TOKEN]"));
    assert!(!output.contains(token));
    assert!(persisted
        .last_errors
        .iter()
        .any(|error| error.contains("[REDACTED:GH_TOKEN]")));
    assert!(persisted
        .last_errors
        .iter()
        .all(|error| !error.contains(token)));
    assert!(db::get_agent_inbox(&pool, &agent.id, true)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn watcher_shell_without_github_auth_injects_no_github_vars() {
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let cfg = WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        ..shell_watcher(
            "test -z \"${GH_TOKEN+x}\" && test -z \"${GITHUB_TOKEN+x}\" && printf no-github-auth"
                .into(),
        )
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;
    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { fetch_config(&pool, &id).await.last_polled_at.is_some() }
    })
    .await;
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].payload.contains("no-github-auth"));
    assert_eq!(
        fetch_config(&pool, &watcher_id)
            .await
            .last_poll_outcome
            .as_deref(),
        Some("fired")
    );
}

#[tokio::test]
async fn watcher_poll_resolves_credential_by_id_over_name() {
    use saturn::api::integrations::CredentialRef;
    // id-first resolution: `source_credential_id` is real, `source_credential_name`
    // is deliberately wrong. Must resolve via id and fire — a name-first
    // regression would credential-error on the bad name instead.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");
    let cred_key = crate::common::test_credential_key();
    let plaintext = "resolved-by-id-not-name";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    let cred = saturn::db::create_credential(&pool, &user.id, "watcher:w:TOKEN", blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: Some(cred.id.clone()),
            source_credential_name: "deliberately-wrong-name".into(),
        }],
        ..shell_watcher("echo \"got=$TOKEN\"".into())
    };
    let now = chrono::Utc::now().timestamp();
    make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(
        inbox.len(),
        1,
        "id-first resolution must fire (the wrong name would not)"
    );
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface the credential resolved by id; got: {}",
        inbox[0].payload
    );
}

#[tokio::test]
async fn watcher_poll_falls_back_to_name_when_id_is_stale() {
    use saturn::api::integrations::CredentialRef;
    // Stale `source_credential_id` (deleted+recreated, or pre-reconcile) must
    // fall back to `source_credential_name` and fire, regardless of lookup batching.
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "alice")
        .await
        .expect("create user");
    let cred_key = crate::common::test_credential_key();
    let plaintext = "resolved-by-name-fallback";
    let blob = saturn::credentials::encrypt(&cred_key, plaintext);
    saturn::db::create_credential(&pool, &user.id, "watcher:w:TOKEN", blob)
        .await
        .expect("stash credential");

    let cfg = WatcherConfig {
        on_fire_message: "fired body: {stdout}".into(),
        persistent: true,
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: Some("stale-id-no-longer-exists".into()),
            source_credential_name: "watcher:w:TOKEN".into(),
        }],
        ..shell_watcher("echo \"got=$TOKEN\"".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &cred_key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let agent_id = agent.id.clone();
    let pool_clone = pool.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let aid = agent_id.clone();
        async move {
            db::get_agent_inbox(&pool, &aid, true)
                .await
                .map(|m| !m.is_empty())
                .unwrap_or(false)
        }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(
        inbox.len(),
        1,
        "stale id must fall back to name resolution and fire (not credential-error)"
    );
    assert!(
        inbox[0].payload.contains(&format!("got={}", plaintext)),
        "fire payload must surface the credential resolved via name fallback; got: {}",
        inbox[0].payload
    );
    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(
        post.consecutive_errors, 0,
        "name fallback is a clean resolution, not an error"
    );
}

#[tokio::test]
async fn missing_referenced_credential_surfaces_clear_error() {
    // Missing referenced credential: must not crash or fire, and must record
    // a human-readable error in last_errors.
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;

    let cfg = WatcherConfig {
        credential_refs: vec![CredentialRef {
            name: "TOKEN".into(),
            source_credential_id: None,
            source_credential_name: "mcp:gone-integration:GONE_VAR".into(),
        }],
        ..shell_watcher("echo never-runs".into())
    };
    let now = chrono::Utc::now().timestamp();
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, now).await;

    let runtime = WatcherRuntime::new();
    let (events_tx, _events_rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events_tx,
            &watcher_test_config(),
            &disabled_sandbox(),
            &crate::common::test_credential_key(),
            &crate::common::empty_interrupt_map(),
        )
        .await
        .expect("tick");

    let pool_clone = pool.clone();
    let id = watcher_id.clone();
    wait_for_async(move || {
        let pool = pool_clone.clone();
        let id = id.clone();
        async move { !fetch_config(&pool, &id).await.last_errors.is_empty() }
    })
    .await;

    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert!(inbox.is_empty(), "missing-credential path must not fire");
    assert_eq!(fetch_last_fire_at(&pool, &watcher_id).await, None);

    let post = fetch_config(&pool, &watcher_id).await;
    assert_eq!(post.consecutive_errors, 1);
    let err = &post.last_errors[0];
    assert!(
        err.contains("not found") || err.contains("decrypt"),
        "last_errors should explain the missing/un-decryptable credential; got: {}",
        err
    );
    assert!(
        err.contains("TOKEN"),
        "error should name the failing env var; got: {}",
        err
    );
}

#[tokio::test]
async fn explicit_github_and_git_credential_refs_win_all_six_collisions() {
    use saturn::api::integrations::CredentialRef;

    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let user = saturn::db::create_user(&pool, "owner").await.unwrap();
    let key = crate::common::test_credential_key();
    let inherited = saturn::credentials::encrypt(&key, "inherited-github-token");
    db::save_github_pat(&pool, &inherited, "inherited-bot", Some(42), None)
        .await
        .unwrap();
    let explicit = [
        ("GH_TOKEN", "explicit-gh-token"),
        ("GITHUB_TOKEN", "explicit-github-token"),
        ("GIT_AUTHOR_NAME", "explicit-author"),
        ("GIT_AUTHOR_EMAIL", "explicit-author@example.test"),
        ("GIT_COMMITTER_NAME", "explicit-committer"),
        ("GIT_COMMITTER_EMAIL", "explicit-committer@example.test"),
    ];
    let mut credential_refs = Vec::new();
    for (name, value) in explicit {
        let source = format!("watcher:precedence:{name}");
        let credential = db::create_credential(
            &pool,
            &user.id,
            &source,
            saturn::credentials::encrypt(&key, value),
        )
        .await
        .unwrap();
        credential_refs.push(CredentialRef {
            name: name.into(),
            source_credential_id: Some(credential.id),
            source_credential_name: source,
        });
    }
    let cfg = WatcherConfig {
        on_fire_message: "result={stdout}".into(),
        persistent: true,
        credential_refs,
        ..shell_watcher("printf '%s|%s|%s|%s|%s|%s' \"$GH_TOKEN\" \"$GITHUB_TOKEN\" \"$GIT_AUTHOR_NAME\" \"$GIT_AUTHOR_EMAIL\" \"$GIT_COMMITTER_NAME\" \"$GIT_COMMITTER_EMAIL\"".into())
    };
    make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events, mut rx) = broadcast::channel(64);
    runtime
        .tick(
            &pool,
            &events,
            &watcher_test_config(),
            &disabled_sandbox(),
            &key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher fire event")
            .unwrap();
        if matches!(
            event,
            saturn::events::SystemEvent::TriggerFired { ref agent_id, .. }
                if agent_id == &agent.id
        ) {
            break;
        }
    }
    let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].payload.contains(
        "explicit-gh-token|explicit-github-token|explicit-author|explicit-author@example.test|explicit-committer|explicit-committer@example.test"
    ));
    assert!(!inbox[0].payload.contains("inherited-github-token"));
    assert!(!inbox[0].payload.contains("inherited-bot"));
}

#[tokio::test]
async fn either_explicit_github_token_alias_suppresses_both_inherited_aliases() {
    use saturn::api::integrations::CredentialRef;

    for (explicit_name, explicit_value, expected) in [
        ("GH_TOKEN", "explicit-gh", "explicit-gh|absent"),
        ("GITHUB_TOKEN", "explicit-github", "absent|explicit-github"),
    ] {
        let pool = crate::common::test_pool().await;
        let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
        let user = saturn::db::create_user(&pool, "owner").await.unwrap();
        let key = crate::common::test_credential_key();
        db::save_github_pat(
            &pool,
            &saturn::credentials::encrypt(&key, "inherited-github-token"),
            "inherited-bot",
            Some(42),
            None,
        )
        .await
        .unwrap();
        let source = format!("watcher:alias:{explicit_name}");
        let credential = db::create_credential(
            &pool,
            &user.id,
            &source,
            saturn::credentials::encrypt(&key, explicit_value),
        )
        .await
        .unwrap();
        let cfg = WatcherConfig {
            on_fire_message: "result={stdout}".into(),
            persistent: true,
            credential_refs: vec![CredentialRef {
                name: explicit_name.into(),
                source_credential_id: Some(credential.id),
                source_credential_name: source,
            }],
            ..shell_watcher(
                "printf '%s|%s' \"${GH_TOKEN-absent}\" \"${GITHUB_TOKEN-absent}\"".into(),
            )
        };
        make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
        let runtime = WatcherRuntime::new();
        let (events, _rx) = broadcast::channel(8);
        runtime
            .tick(
                &pool,
                &events,
                &watcher_test_config(),
                &disabled_sandbox(),
                &key,
                &crate::common::empty_interrupt_map(),
            )
            .await
            .unwrap();
        let pool_clone = pool.clone();
        let agent_id = agent.id.clone();
        wait_for_async(move || {
            let pool = pool_clone.clone();
            let agent_id = agent_id.clone();
            async move {
                db::get_agent_inbox(&pool, &agent_id, true)
                    .await
                    .is_ok_and(|messages| !messages.is_empty())
            }
        })
        .await;
        let inbox = db::get_agent_inbox(&pool, &agent.id, true).await.unwrap();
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
    let pool = crate::common::test_pool().await;
    let agent = crate::common::create_test_agent(&pool, "watcher-target", None).await;
    let key = crate::common::test_credential_key();
    let secret_prefix = "distinct-inherited-prefix";
    let secret_suffix = "distinct-inherited-suffix";
    let token = format!("{secret_prefix}{}{secret_suffix}", "s".repeat(512));
    let encrypted = saturn::credentials::encrypt(&key, &token);
    db::save_github_pat(&pool, &encrypted, "watcher-bot", Some(42), None)
        .await
        .unwrap();
    let padding = "x".repeat(4096 - token.len() - secret_prefix.len() / 2);
    let cfg = WatcherConfig {
        on_fire_message: "result={stdout}".into(),
        ..shell_watcher(format!(
            "printf '%s%s%s' \"$GH_TOKEN\" '{padding}' \"$GH_TOKEN\""
        ))
    };
    let watcher_id = make_watcher(&pool, &agent.id, &cfg, chrono::Utc::now().timestamp()).await;
    let runtime = WatcherRuntime::new();
    let (events, mut rx) = broadcast::channel(128);
    runtime
        .tick(
            &pool,
            &events,
            &watcher_test_config(),
            &disabled_sandbox(),
            &key,
            &crate::common::empty_interrupt_map(),
        )
        .await
        .unwrap();

    let mut public_payloads = Vec::new();
    let mut fork_id = None;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("ephemeral watcher events")
            .unwrap();
        match event {
            saturn::events::SystemEvent::MessageSent { payload, .. } => {
                public_payloads.push(payload);
            }
            saturn::events::SystemEvent::WatcherFireForked {
                fork_id: id,
                message,
                ..
            } => {
                fork_id = Some(id);
                public_payloads.push(message);
            }
            saturn::events::SystemEvent::TriggerFired {
                integration_id,
                message_preview,
                ..
            } if integration_id == watcher_id => {
                public_payloads.push(message_preview);
                break;
            }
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
        .any(|payload| payload.contains("[REDACTED:GH_TOKEN]")));

    let fork_id = fork_id.expect("watcher fork id");
    let private = db::get_agent_inbox(&pool, &fork_id, true).await.unwrap();
    assert_eq!(private.len(), 1);
    assert!(private[0].payload.contains(&token));
    assert!(private[0].payload.contains(secret_prefix));
    let persisted = fetch_config(&pool, &watcher_id).await;
    let diagnostic = persisted.last_poll_output.unwrap();
    assert!(diagnostic.contains("[REDACTED:GH_TOKEN]"));
    assert!(!diagnostic.contains(&token));
    assert!(!diagnostic.contains(secret_prefix));
    assert!(!diagnostic.contains(secret_suffix));
}
