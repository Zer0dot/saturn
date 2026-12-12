use super::*;

#[tokio::test]
async fn jev_decisions_record_stage_and_probability() {
    let mut env = env().await;
    let (judges, cheap, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.9)),
        Some(cascade::tests::FakeLlm::new(
            r#"{"allow":true,"reason":"x"}"#,
            r#"{"reason":"runs an unseen script"}"#,
        )),
        None,
    );
    env.judges = judges;
    let decision = decide(&ctx(&env, true), "bash", &json!({"command": JUDGED})).await;
    assert!(decision
        .blocked_message()
        .unwrap()
        .contains("runs an unseen script"));
    assert_eq!(cheap.unwrap().reason_calls(), 1);
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (
            rows[0].stage.as_deref(),
            rows[0].jev_p,
            rows[0].source.as_str()
        ),
        (Some("jev"), Some(0.9), "classifier")
    );
    let body = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(
        (body["stage"].clone(), body["jev_p"].clone()),
        (json!("jev"), json!(0.9))
    );
    decide(&ctx(&env, true), "bash", &json!({"command":"sudo ls"})).await;
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (rows[0].stage.as_deref(), rows[0].jev_p),
        (Some("rule"), None)
    );
}

#[tokio::test]
async fn escalated_allows_record_the_llm_stage() {
    let mut env = env().await;
    let (judges, _, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.3)),
        Some(cascade::tests::FakeLlm::allowing()),
        None,
    );
    env.judges = judges;
    let decision = decide(&ctx(&env, true), "bash", &json!({"command": JUDGED})).await;
    assert_eq!(decision, Decision::Allow);
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (
            rows[0].decision.as_str(),
            rows[0].stage.as_deref(),
            rows[0].jev_p
        ),
        ("allow", Some("llm"), Some(0.3))
    );
}

#[tokio::test]
async fn the_second_layer_uses_the_cheap_tier_or_the_pinned_model() {
    let mut env = env().await;
    let deny = || cascade::tests::FakeLlm::new(r#"{"allow":false,"reason":"no"}"#, "x");
    let (judges, cheap, pinned) = fake_judges(None, Some(deny()), Some(("m-pinned", deny())));
    let (cheap, pinned) = (cheap.unwrap(), pinned.unwrap());
    env.judges = judges;
    let args = json!({"command": JUDGED});
    decide(&ctx(&env, true), "bash", &args).await;
    assert_eq!((cheap.calls(), pinned.calls()), (1, 0));
    store_layer(&env, true, SecondLayerModel::Model("m-pinned".into())).await;
    decide(&ctx(&env, true), "bash", &args).await;
    assert_eq!((cheap.calls(), pinned.calls()), (1, 1));
    store_layer(&env, true, SecondLayerModel::Model("m-unusable".into())).await;
    let decision = decide(&ctx(&env, true), "bash", &args).await;
    assert_eq!(
        decision,
        Decision::Block {
            reason: classifier::NO_MODEL.into(),
            source: DecisionSource::FailClosed
        }
    );
    assert_eq!((cheap.calls(), pinned.calls()), (1, 1));
}

#[tokio::test]
async fn an_off_layer_never_calls_the_llm() {
    let mut env = env().await;
    let (judges, cheap, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.3)),
        Some(cascade::tests::FakeLlm::new(
            r#"{"allow":false,"reason":"no"}"#,
            "x",
        )),
        None,
    );
    env.judges = judges;
    store_layer(&env, false, SecondLayerModel::Cheap).await;
    let args = json!({"command": JUDGED});
    assert_eq!(
        decide(&ctx(&env, true), "bash", &args).await,
        Decision::Allow
    );
    assert_eq!(cheap.as_ref().unwrap().calls(), 0);
    env.judges.jev = None;
    let decision = decide(&ctx(&env, true), "bash", &args).await;
    assert!(matches!(
        decision,
        Decision::Block {
            source: DecisionSource::FailClosed,
            ..
        }
    ));
    assert_eq!(cheap.unwrap().calls(), 0);
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!((rows[0].stage.as_deref(), rows[0].jev_p), (None, None));
}

#[tokio::test]
async fn second_layer_defaults_on_cheap_and_round_trips() {
    let env = env().await;
    assert_eq!(
        load_second_layer(&env.pool).await.unwrap(),
        SecondLayer::default()
    );
    assert_eq!(
        serde_json::to_value(SecondLayer::default()).unwrap(),
        json!({"enabled": true, "model": "cheap"})
    );
    store_layer(
        &env,
        false,
        SecondLayerModel::Model("claude-haiku-4-5".into()),
    )
    .await;
    let stored = load_second_layer(&env.pool).await.unwrap();
    assert_eq!(
        serde_json::to_value(&stored).unwrap(),
        json!({"enabled": false, "model": "claude-haiku-4-5"})
    );
    save_auto_defaults(&env).await;
    assert_eq!(load_second_layer(&env.pool).await.unwrap(), stored);
    crate::db::set_setting(&env.pool, SECOND_LAYER_KEY, "{\"enabled\":false}")
        .await
        .unwrap();
    let error = load_second_layer(&env.pool).await.unwrap_err();
    assert!(error.contains("unreadable"), "{error}");
}

#[tokio::test]
async fn an_unreadable_second_layer_blocks_without_calling_any_judge() {
    use std::sync::Arc;
    let mut env = env().await;
    let jev = Arc::new(cascade::tests::FakeJev::p(0.0));
    let cheap = Arc::new(cascade::tests::FakeLlm::allowing());
    env.judges = JudgeSource {
        cheap: Some(cheap.clone() as Arc<dyn Completer>),
        resolve: None,
        jev: Some(jev.clone() as Arc<dyn Scorer>),
    };
    save_auto_defaults(&env).await;
    crate::db::set_setting(&env.pool, SECOND_LAYER_KEY, "{\"enabled\":false}")
        .await
        .unwrap();
    let decision = decide(&ctx(&env, true), "bash", &json!({"command": JUDGED})).await;
    assert_eq!(
        decision,
        Decision::Block {
            reason: SECOND_LAYER_UNREADABLE.into(),
            source: DecisionSource::FailClosed
        }
    );
    assert_eq!((*jev.calls.lock().unwrap(), cheap.calls()), (0, 0));
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (rows[0].stage.as_deref(), rows[0].source.as_str()),
        (Some("rule"), "fail_closed")
    );
}

#[tokio::test]
async fn jev_cutoff_defaults_round_trips_and_validates() {
    let env = env().await;
    assert_eq!(load_jev_allow_below(&env.pool).await, cascade::ALLOW_BELOW);
    assert_eq!(
        load_jev_block_at(&env.pool, true).await,
        cascade::SOLO_BLOCK_AT
    );
    assert_eq!(load_jev_block_at(&env.pool, false).await, cascade::BLOCK_AT);
    let rules = Rules::default();
    let save = |allow_below, block_at| {
        let cutoffs = JevCutoffs {
            allow_below,
            block_at,
        };
        save_all_settings(
            &env.pool,
            Some(Mode::Auto),
            Some(&rules),
            None,
            cutoffs,
            None,
        )
    };
    save(Some(0.35), None).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.35);
    save(None, Some(0.8)).await.unwrap();
    assert_eq!(load_jev_block_at(&env.pool, false).await, 0.8);
    save(None, None).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.35);
    assert_eq!(load_jev_block_at(&env.pool, true).await, 0.8);
    for (allow, block) in [
        (Some(-0.01), None),
        (Some(0.81), None),
        (None, Some(0.3)),
        (Some(0.6), Some(0.5)),
        (None, Some(1.01)),
        (Some(f64::NAN), None),
    ] {
        assert!(save(allow, block).await.is_err(), "{allow:?} {block:?}");
    }
    save(Some(0.6), Some(0.6)).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.6);
    crate::db::set_setting(&env.pool, JEV_ALLOW_BELOW_KEY, "1.5")
        .await
        .unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.0);
    crate::db::set_setting(&env.pool, JEV_BLOCK_AT_KEY, "x")
        .await
        .unwrap();
    assert_eq!(load_jev_block_at(&env.pool, true).await, cascade::BLOCK_AT);
}

#[tokio::test]
async fn an_omitted_block_cutoff_is_checked_at_its_effective_value() {
    let env = env().await;
    let off = SecondLayer {
        enabled: false,
        ..SecondLayer::default()
    };
    let allow = |v| JevCutoffs {
        allow_below: Some(v),
        block_at: None,
    };
    assert!(check_jev_cutoffs(&env.pool, allow(0.7), Some(&off))
        .await
        .is_err());
    assert!(check_jev_cutoffs(&env.pool, allow(0.7), None).await.is_ok());
    let rules = Rules::default();
    save_all_settings(
        &env.pool,
        Some(Mode::Auto),
        Some(&rules),
        Some(&off),
        allow(0.3),
        None,
    )
    .await
    .unwrap();
    assert!(check_jev_cutoffs(&env.pool, allow(0.7), None)
        .await
        .is_err());
    let on = SecondLayer::default();
    assert!(check_jev_cutoffs(&env.pool, allow(0.7), Some(&on))
        .await
        .is_ok());
}

#[tokio::test]
async fn prune_keeps_each_agents_latest_floor_row() {
    let env = env().await;
    let rows = [
        ("a", "block", None),
        ("a", "allow", Some(0.95)),
        ("b", "allow", Some(0.1)),
        ("a", "allow", Some(0.1)),
        ("c", "block", None),
        ("c", "allow", None),
    ];
    for (i, (agent, decision, jev_p)) in rows.into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO approval_decisions \
                 (id, agent_id, tool, summary, decision, reason, source, jev_p, created_at) \
                 VALUES (?, ?, 'bash', 's', ?, '', 'classifier', ?, ?)",
        )
        .bind(i.to_string())
        .bind(agent)
        .bind(decision)
        .bind(jev_p)
        .bind(i as i64)
        .execute(&env.pool)
        .await
        .unwrap();
    }
    prune(&env.pool, 1, 0.9).await;
    let kept: Vec<(String,)> = sqlx::query_as("SELECT id FROM approval_decisions ORDER BY id")
        .fetch_all(&env.pool)
        .await
        .unwrap();
    let kept: Vec<&str> = kept.iter().map(|(id,)| id.as_str()).collect();
    assert_eq!(kept, ["1", "4", "5"]);
}

#[tokio::test]
async fn a_jev_block_goes_to_the_llm_once_the_user_speaks_after_it() {
    let mut env = env().await;
    let (judges, cheap, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.95)),
        Some(cascade::tests::FakeLlm::new(
            r#"{"allow":false,"reason":"still risky"}"#,
            r#"{"reason":"runs third-party code"}"#,
        )),
        None,
    );
    env.judges = judges;
    let cheap = cheap.unwrap();
    let agent = agent(&env.pool, "pg").await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &agent;
    let args = json!({"command": JUDGED});
    let verdicts = |l: &cascade::tests::FakeLlm| l.calls() - l.reason_calls();
    let blocked = |d: &Decision| match d {
        Decision::Block { reason, .. } => reason.clone(),
        Decision::Allow => panic!("allowed"),
    };
    let age = || async {
        sqlx::query("UPDATE approval_decisions SET created_at = created_at - 10")
            .execute(&env.pool)
            .await
            .unwrap();
    };
    let user = || crate::db::MessageSender::User("u".into());
    say(&env.pool, user(), &agent, "set up a local Postgres").await;
    let first = blocked(&decide(&ctx, "bash", &args).await);
    assert_eq!(first, "[Jev 0.95] runs third-party code", "no floor yet");
    assert_eq!(verdicts(&cheap), 0);
    age().await;
    say(&env.pool, user(), &agent, "I ALLOW THIS").await;
    let later = chrono::Utc::now().timestamp() + 5;
    for (id, tool) in [("ls", "bash"), ("drift", "watcher_drift")] {
        sqlx::query(
            "INSERT INTO approval_decisions \
                 (id, agent_id, tool, summary, decision, reason, source, jev_p, created_at) \
                 VALUES (?, ?, ?, 's', 'allow', '', 'classifier', ?, ?)",
        )
        .bind(id)
        .bind(&agent)
        .bind(tool)
        .bind(if tool == "bash" { 0.1 } else { 0.99 })
        .bind(later)
        .execute(&env.pool)
        .await
        .unwrap();
    }
    let after = blocked(&decide(&ctx, "bash", &args).await);
    assert_eq!(after, "[LLM judge] still risky", "an allowed call keeps it");
    assert_eq!(verdicts(&cheap), 1);
    let again = blocked(&decide(&ctx, "bash", &args).await);
    assert!(again.starts_with("[Jev 0.95]"), "{again}");
    assert_eq!(verdicts(&cheap), 1);
}

struct SlowJev;

impl Scorer for SlowJev {
    fn score<'a>(
        &'a self,
        _: &'a classifier::Prompt,
    ) -> futures::future::BoxFuture<'a, Result<jev::JevAnswer, jev::JevError>> {
        Box::pin(async {
            tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
            Ok(jev::JevAnswer {
                p_block: 0.95,
                input_tokens: None,
                model: None,
            })
        })
    }
}

#[tokio::test]
async fn approval_sent_while_a_call_is_judged_counts_for_the_next() {
    let mut env = env().await;
    let (mut judges, cheap, _) = fake_judges(
        None,
        Some(cascade::tests::FakeLlm::new(
            r#"{"allow":true,"reason":"approved"}"#,
            r#"{"reason":"risky"}"#,
        )),
        None,
    );
    judges.jev = Some(std::sync::Arc::new(SlowJev));
    env.judges = judges;
    let cheap = cheap.unwrap();
    let agent = agent(&env.pool, "pg").await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &agent;
    let args = json!({"command": JUDGED});
    let before = chrono::Utc::now().timestamp();
    assert!(decide(&ctx, "bash", &args)
        .await
        .blocked_message()
        .is_some());
    let after = chrono::Utc::now().timestamp();
    let (judged_at,): (i64,) = sqlx::query_as("SELECT created_at FROM approval_decisions")
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert!(judged_at < after, "{before} {judged_at} {after}");
    let user = crate::db::MessageSender::User("u".into());
    say(&env.pool, user, &agent, "yes, run it").await;
    sqlx::query("UPDATE messages SET created_at = ?")
        .bind(judged_at + 1)
        .execute(&env.pool)
        .await
        .unwrap();
    assert_eq!(decide(&ctx, "bash", &args).await, Decision::Allow);
    assert_eq!(cheap.calls() - cheap.reason_calls(), 1);
}

#[tokio::test]
async fn decide_routes_by_the_stored_jev_cutoff() {
    let mut env = env().await;
    let (judges, cheap, _) = fake_judges(
        Some(cascade::tests::FakeJev::p(0.25)),
        Some(cascade::tests::FakeLlm::new(
            r#"{"allow":false,"reason":"no"}"#,
            "x",
        )),
        None,
    );
    env.judges = judges;
    let cheap = cheap.unwrap();
    let args = json!({"command": JUDGED});
    assert!(decide(&ctx(&env, true), "bash", &args).await != Decision::Allow);
    assert_eq!(cheap.calls(), 1);
    save_all_settings(
        &env.pool,
        Some(Mode::Auto),
        Some(&Rules::default()),
        None,
        JevCutoffs {
            allow_below: Some(0.3),
            block_at: None,
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        decide(&ctx(&env, true), "bash", &args).await,
        Decision::Allow
    );
    assert_eq!(cheap.calls(), 1);
    let rows = recent_decisions(&env.pool, 1).await.unwrap();
    assert_eq!(
        (rows[0].stage.as_deref(), rows[0].jev_p),
        (Some("jev"), Some(0.25))
    );
}

#[test]
fn second_layer_models_validate() {
    assert_eq!(
        SecondLayerModel::parse(" cheap ").unwrap(),
        SecondLayerModel::Cheap
    );
    assert_eq!(
        SecondLayerModel::parse("anthropic::claude-haiku-4-5").unwrap(),
        SecondLayerModel::Model("anthropic::claude-haiku-4-5".into())
    );
    let long = "m".repeat(MODEL_ID_CHARS + 1);
    for bad in ["", "  ", "two words", "a\u{7}b", long.as_str()] {
        assert!(SecondLayerModel::parse(bad).is_err(), "{bad:?}");
    }
    assert!(serde_json::from_value::<SecondLayer>(json!({"enabled": true, "model": ""})).is_err());
    assert!(serde_json::from_value::<SecondLayer>(
        json!({"enabled": true, "model": "cheap", "x": 1})
    )
    .is_err());
}
