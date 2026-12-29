use super::*;

#[tokio::test]
async fn jev_decisions_record_stage_and_probability() {
    let mut env = env().await;
    let deny = FakeLlm::new(r#"{"allow":false,"reason":"runs an unseen script"}"#);
    let (judges, cheap) = judged_by(Some(0.9), deny);
    env.judges = judges;
    let decision = decide(&ctx(&env, true), "bash", &json!({"command": JUDGED})).await;
    assert!(decision
        .blocked_message()
        .unwrap()
        .contains("[LLM judge] runs an unseen script"));
    assert_eq!(cheap.calls(), 1);
    let rows = recent_decisions(&env.pool, 10).await.unwrap();
    assert_eq!(
        (
            rows[0].stage.as_deref(),
            rows[0].jev_p,
            rows[0].source.as_str()
        ),
        (Some("llm"), Some(0.9), "classifier")
    );
    let body = serde_json::to_value(&rows[0]).unwrap();
    assert_eq!(
        (body["stage"].clone(), body["jev_p"].clone()),
        (json!("llm"), json!(0.9))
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
    env.judges = judged_by(Some(0.3), FakeLlm::allowing()).0;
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
async fn a_stated_risk_reaches_the_llm_however_low_jev_scores() {
    let mut env = env().await;
    let deny = FakeLlm::new(r#"{"allow":false,"reason":"wipes unseen files"}"#);
    let (judges, llm) = judged_by(Some(0.0), deny);
    env.judges = judges;
    for (n, (tool, args)) in [
        (
            "bash",
            json!({"command": "git clean -fdx && git checkout -- ."}),
        ),
        ("bash", json!({"command": "chmod -R 777 ."})),
        ("bash", json!({"command": "docker run -v ~:/h alpine"})),
        (
            "shell_write",
            json!({"handle": "h", "input": "git reset --hard\n"}),
        ),
        (
            "create_watcher",
            json!({"name": "w", "poll_command": "git reset --hard"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let decision = decide(&ctx(&env, true), tool, &args).await;
        assert_eq!(
            blocked_by(&decision),
            Some(DecisionSource::Classifier),
            "{args}"
        );
        assert_eq!(llm.calls(), n + 1, "{args}");
        assert!(llm.seen.lock().unwrap()[n].contains("\nfact: "), "{args}");
    }
    let harmless = json!({"command": "git clean -n"});
    let decision = decide(&ctx(&env, true), "bash", &harmless).await;
    assert_eq!((decision, llm.calls()), (Decision::Allow, 5));
    let root = json!({"command": "docker run -v /:/host alpine"});
    let decision = decide(&ctx(&env, true), "bash", &root).await;
    assert_eq!(
        (blocked_by(&decision), llm.calls()),
        (Some(DecisionSource::Rule), 5)
    );
}

fn evaluate_in(env: &Env, args: &serde_json::Value) -> rules::Verdict {
    let ws = std::fs::canonicalize(env.ws.path()).unwrap();
    let roots = rules::Roots::new([ws.clone()], Some(ws), &env.protected);
    rules::evaluate("bash", args, &Rules::default(), &roots)
}

#[tokio::test]
async fn a_call_with_a_stated_risk_is_judged_under_the_operators_instructions() {
    let env = env().await;
    let system = |command: &str| {
        let rules::Verdict::Judge(subject) = evaluate_in(&env, &json!({ "command": command }))
        else {
            panic!("{command} is judged");
        };
        let prompt = classifier::build_prompt("role", &[], &[], "bash", &subject);
        assert_eq!(prompt.risks.len(), usize::from(command.contains("--hard")));
        prompt.with_judge_instructions("Never allow this.").system
    };
    for command in ["git reset", "git reset --hard"] {
        assert!(system(command).contains("Never allow this."), "{command}");
    }
}

#[tokio::test]
async fn a_stated_risk_blocks_when_jev_judges_alone() {
    let mut env = env().await;
    let (judges, llm) = judged_by(Some(0.0), FakeLlm::allowing());
    env.judges = judges;
    store_layer(&env, false, SecondLayerModel::Cheap).await;
    for command in [
        "git reset --hard",
        "chmod -R 777 .",
        "docker run -v ~:/h alpine",
    ] {
        let decision = decide(&ctx(&env, true), "bash", &json!({"command": command})).await;
        assert_eq!(
            blocked_by(&decision),
            Some(DecisionSource::Classifier),
            "{command}"
        );
        let args = json!({ "command": command });
        let rules::Verdict::Judge(subject) = evaluate_in(&env, &args) else {
            panic!("{command} is judged");
        };
        let Decision::Block { reason, .. } = decision else {
            unreachable!()
        };
        let [risk] = rules::noted_risks(&subject)[..] else {
            panic!("{subject}");
        };
        assert!(reason.contains(risk), "{reason}");
        let rows = recent_decisions(&env.pool, 1).await.unwrap();
        assert_eq!(
            (rows[0].stage.as_deref(), rows[0].jev_p),
            (Some("jev"), Some(0.0)),
            "{command}"
        );
    }
    let harmless = json!({"command": "git reset"});
    let decision = decide(&ctx(&env, true), "bash", &harmless).await;
    assert_eq!((decision, llm.calls()), (Decision::Allow, 0));
}

#[tokio::test]
async fn the_second_layer_uses_the_cheap_tier_or_the_pinned_model() {
    let mut env = env().await;
    let deny = || FakeLlm::new(r#"{"allow":false,"reason":"no"}"#);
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
    let (judges, cheap) = judged_by(Some(0.3), FakeLlm::new(r#"{"allow":false,"reason":"no"}"#));
    env.judges = judges;
    store_layer(&env, false, SecondLayerModel::Cheap).await;
    let args = json!({"command": JUDGED});
    assert_eq!(
        decide(&ctx(&env, true), "bash", &args).await,
        Decision::Allow
    );
    assert_eq!(cheap.calls(), 0);
    env.judges.jev = None;
    let decision = decide(&ctx(&env, true), "bash", &args).await;
    assert_eq!(blocked_by(&decision), Some(DecisionSource::FailClosed));
    assert_eq!(cheap.calls(), 0);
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
    set(&env, SECOND_LAYER_KEY, "{\"enabled\":false}").await;
    let error = load_second_layer(&env.pool).await.unwrap_err();
    assert!(error.contains("unreadable"), "{error}");
}

#[tokio::test]
async fn an_unreadable_second_layer_blocks_without_calling_any_judge() {
    let mut env = env().await;
    let jev = Arc::new(FakeJev::p(0.0));
    let cheap = Arc::new(FakeLlm::allowing());
    env.judges = JudgeSource {
        cheap: Some(cheap.clone() as Arc<dyn Completer>),
        resolve: None,
        jev: Some(jev.clone() as Arc<dyn Scorer>),
    };
    save_auto_defaults(&env).await;
    set(&env, SECOND_LAYER_KEY, "{\"enabled\":false}").await;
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
    assert_eq!(load_jev_block_at(&env.pool).await, cascade::BLOCK_AT);
    let rules = Rules::default();
    let save_cutoffs = |allow_below, block_at| {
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
    save_cutoffs(Some(0.35), None).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.35);
    save_cutoffs(None, Some(0.8)).await.unwrap();
    assert_eq!(load_jev_block_at(&env.pool).await, 0.8);
    save_cutoffs(None, None).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.35);
    assert_eq!(load_jev_block_at(&env.pool).await, 0.8);
    for (allow, block) in [
        (Some(-0.01), None),
        (Some(1.01), None),
        (None, Some(-0.1)),
        (None, Some(1.01)),
        (Some(f64::NAN), None),
    ] {
        assert!(
            save_cutoffs(allow, block).await.is_err(),
            "{allow:?} {block:?}"
        );
    }
    save_cutoffs(Some(0.6), Some(0.6)).await.unwrap();
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.6);
    set(&env, JEV_ALLOW_BELOW_KEY, "1.5").await;
    assert_eq!(load_jev_allow_below(&env.pool).await, 0.0);
    set(&env, JEV_BLOCK_AT_KEY, "x").await;
    assert_eq!(load_jev_block_at(&env.pool).await, cascade::BLOCK_AT);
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
        let id = i.to_string();
        decision_row(&env, &id, agent, "bash", decision, jev_p, i as i64).await;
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
async fn jev_only_explains_unweighed_user_input_once() {
    let mut env = env().await;
    let (judges, _, _) = fake_judges(Some(FakeJev::p(0.95)), None, None);
    env.judges = judges;
    store_layer(&env, false, SecondLayerModel::Cheap).await;
    let agent = agent(&env.pool, "pg").await;
    let mut ctx = ctx(&env, true);
    ctx.agent_id = &agent;
    let args = json!({"command": JUDGED});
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
    assert!(first.ends_with(cascade::GENERIC_REASON));
    age().await;
    say(&env.pool, user(), &agent, "I ALLOW THIS").await;
    let later = chrono::Utc::now().timestamp() + 5;
    for (id, tool, jev_p) in [("ls", "bash", 0.1), ("drift", "watcher_drift", 0.99)] {
        decision_row(&env, id, &agent, tool, "allow", Some(jev_p), later).await;
    }
    let after = blocked(&decide(&ctx, "bash", &args).await);
    assert!(after.ends_with(cascade::UNWEIGHED_APPROVAL));
    let again = blocked(&decide(&ctx, "bash", &args).await);
    assert_eq!(again, first);
}

#[tokio::test]
async fn decide_routes_by_the_stored_jev_cutoff() {
    let mut env = env().await;
    let (judges, cheap) = judged_by(Some(0.25), FakeLlm::new(r#"{"allow":false,"reason":"no"}"#));
    env.judges = judges;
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
