use super::*;
use crate::{
    credentials::{encrypt, CredentialKey},
    tools::mcp_catalog::{find_by_slug, with_local_http},
};
use std::{sync::Arc, time::Instant};
use wiremock::{
    matchers::{body_json, header, method},
    Mock, MockServer, ResponseTemplate,
};

#[test]
fn chat_receipts_precede_agent_response_and_survive_reconnect_without_repeats() {
    with_local_http(async {
        for slug in ["discord", "slack"] {
            exercise(slug).await;
        }
    });
}

async fn exercise(slug: &str) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::run_migrations(&pool).await.unwrap();
    let target = db::create_agent(&pool, slug, None, None, None, None, None, None, false)
        .await
        .unwrap();
    let user = db::create_user(&pool, "owner").await.unwrap();
    let key = Arc::new(CredentialKey::from_secret("fixture"));
    let (events, _) = tokio::sync::broadcast::channel(8);
    let ctx = PollContext {
        pool: &pool,
        credential_key: &key,
        events: &events,
        config: &Arc::default(),
        sandbox: &Arc::default(),
        interrupt_map: &Default::default(),
        github_token_cache: &Default::default(),
    };
    let (channel, token, name, auth, initial, id, empty, expected) = if slug == "discord" {
        (
            "123",
            "bot-fixture",
            "DISCORD_BOT_TOKEN",
            "Bot bot-fixture",
            "100",
            "103",
            json!([]),
            json!({}),
        )
    } else {
        (
            "D0123456789",
            "xoxb-fixture",
            "SLACK_BOT_TOKEN",
            "Bearer xoxb-fixture",
            "1800000000.000000",
            "1800000000.000005",
            json!({"ok":true,"messages":[],"has_more":false}),
            json!({"channel_id":"D0123456789","thread_ts":"1800000000.000005","status":"processing"}),
        )
    };
    let args = if slug == "slack" {
        json!({"slug":slug,"revision":"rev","allowed_user_ids":[]})
    } else {
        json!({"slug":slug,"channel_id":channel,"user_id":"456"})
    };
    let mut entry = find_by_slug(slug).unwrap();
    let chat = Chat::for_slug(slug).unwrap();
    chat.configure(&mut entry, &args).unwrap();
    let part = entry.watcher.unwrap();
    let mut hp = part.http_poll.unwrap();
    hp.cursor = Some(initial.into());
    let credential = db::create_credential(&pool, &user.id, name, encrypt(&key, token))
        .await
        .unwrap();
    let mut cfg = json!({"common_install":args,"http_poll":hp,"enabled":true,"persistent":true,"interval_seconds":5,"poll_command":"","on_fire_message":part.on_fire_message,"credential_refs":[{"name":name,"source_credential_name":name,"source_credential_id":credential.id}]});
    use sha2::{Digest, Sha256};
    let code = format!("saturn-{}", uuid::Uuid::new_v4().simple());
    if slug == "slack" {
        cfg["slack_pair"] = json!({"issued":0,"expires":now()+600,"digest":format!("{:x}",Sha256::digest(code.as_bytes()))});
    }
    let watcher = db::create_integration(
        &pool,
        "watcher",
        "watcher",
        slug,
        &cfg.to_string(),
        false,
        "self_only",
        "agent",
        &target.id,
    )
    .await
    .unwrap();
    db::create_agent_integration(&pool, &target.id, &watcher.id)
        .await
        .unwrap();
    let server = MockServer::start().await;
    if slug == "discord" {
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/123"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id":"123","type":0,"guild_id":"50"})),
            )
            .expect(2)
            .mount(&server)
            .await;
    }
    if slug == "slack" {
        let ts = "1800000000.000003";
        Mock::given(method("GET")).and(header("authorization",auth))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"has_more":true,"messages":[{"user":"U33","type":"message","text":"denied","ts":"1800000000.000004"}]})))
            .up_to_n_times(1).expect(1).mount(&server).await;
        Mock::given(method("GET")).and(wiremock::matchers::query_param("latest","1800000000.000004"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"has_more":false,"messages":[{"ts":ts,"user":"U01","type":"message","text":"accepted history"}]})))
            .up_to_n_times(1).expect(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(body_json(
                json!({"status":"processing","channel_id":channel,"thread_ts":"1800000000.000001"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_json(
                json!({"status":"processing","channel_id":channel,"thread_ts":"1800000000.000004"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_json(
                json!({"status":"processing","channel_id":channel,"thread_ts":ts}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(2))
                    .set_body_json(json!({"ok":true})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(header("authorization", auth))
        .respond_with(ResponseTemplate::new(200).set_body_json(empty))
        .expect(if slug == "slack" { 1 } else { 2 })
        .mount(&server)
        .await;
    let (observer, mut observed) = mpsc::unbounded_channel();
    Mock::given(method("POST"))
        .and(header("authorization", auth))
        .and(body_json(expected))
        .respond_with(move |_: &wiremock::Request| {
            observer.send(Instant::now()).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({"ok":true}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let binding = Binding {
        ctx: &ctx,
        watcher: &watcher,
        target: &target,
        workspace: None,
        credentials: &[(name.into(), token.into())],
        chat,
        fixture: Some(&server.uri()),
    };
    let mut session = binding.session().unwrap();
    if slug == "slack" {
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/auth.test"))
            .and(header("authorization", auth))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"team_id":"T1","user_id":"U999"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        session.slack = Some(binding.slack_identity(&session, &hp).await.unwrap());
        let (tx, rx) = mpsc::channel(10);
        tx.try_send(Event::Ready).unwrap();
        for (user, dm, body) in [
            ("U33", channel, "not a code"),
            ("U01", channel, code.as_str()),
            ("U33", "D99999999", code.as_str()),
        ] {
            tx.try_send(Event::Message(
                json!({"type":"message","channel":dm,"user":user,"text":body,"ts":initial}),
            ))
            .unwrap();
        }
        drop(tx);
        binding.consume(&session, hp.clone(), rx).await.unwrap();
        let paired = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(paired.config["slack_routes"]["owner"], "U01");
        assert!(paired.config.get("slack_pair").is_none());
        assert!(db::get_agent_inbox(&pool, &target.id, true)
            .await
            .unwrap()
            .is_empty());
    }
    let (denied, accepted) = if slug == "discord" {
        (
            json!({"channel_id":channel,"id":"102","type":0,"author":{"id":"777"},"content":"denied"}),
            json!({"channel_id":channel,"id":id,"type":0,"author":{"id":"456"},"content":"<@55> accepted","mentions":[{"id":"55"}]}),
        )
    } else {
        (
            json!({"channel":channel,"ts":"1800000000.000004","user":"U01","bot_id":"B12","type":"message","text":"denied"}),
            json!({"channel":channel,"ts":id,"user":"U01","type":"message","text":"accepted"}),
        )
    };
    for reconnect in [false, true] {
        let (tx, rx) = mpsc::channel(12);
        let started = Instant::now();
        tx.try_send(if slug == "discord" {
            Event::DiscordReady("55".into())
        } else {
            Event::Ready
        })
        .unwrap();
        if slug == "slack" {
            tx.try_send(Event::Message(json!({"channel":channel,"type":"message","user":"U01","text":"accepted earlier reply","ts":"1800000000.000002","thread_ts":"1800000000.000001"}))).unwrap();
            tx.try_send(Event::Message(json!({"channel":channel,"type":"message","user":"U01","text":"accepted follow-up","ts":"1800000000.000006","thread_ts":id}))).unwrap();
        }
        for item in [
            json!({"channel":channel,"channel_id":channel,"id":"broken","ts":"malformed"}),
            json!({"channel":channel,"type":"message","user":"U33","text":"denied","ts":"1800000000.000005"}),
            json!({"channel":"D44444444","type":"message","user":"U01","text":"denied","ts":"1800000000.000006"}),
            json!({"channel":channel,"type":"message","user":"U01","text":code,"ts":"1800000000.000006"}),
            denied.clone(),
            accepted.clone(),
            json!({"channel":channel,"type":"message","user":"U01","text":"accepted saturn-app-client","ts":"1800000000.000004"}),
            accepted.clone(),
        ] {
            tx.try_send(Event::Message(item)).unwrap();
        }
        drop(tx);
        let simulated_agent = async {
            if !reconnect {
                // Keep the simulated agent blocked while awaiting the live receipt.
                let receipt = tokio::time::timeout(Duration::from_millis(1500), observed.recv())
                    .await
                    .expect("receipt blocked by earlier history or agent")
                    .unwrap();
                let elapsed = receipt - started;
                eprintln!("{slug} event → visible receipt request (loopback): {elapsed:?}");
            }
        };
        let (delivery, ()) =
            tokio::join!(binding.consume(&session, hp.clone(), rx), simulated_agent);
        delivery.unwrap();
        let row = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        hp = serde_json::from_value(row.config["http_poll"].clone()).unwrap();
        if slug == "slack" {
            assert_eq!(row.config["slack_routes"]["cursors"][channel], id);
            assert_eq!(
                row.config["slack_routes"]["thread_cursors"][channel],
                "1800000000.000006"
            );
            let replies = row.config["slack_replies"].as_object().unwrap();
            assert_eq!(replies.values().filter(|r| r["thread_ts"] == id).count(), 2);
        } else {
            assert_eq!(hp.cursor.as_deref(), Some(id));
        }
        let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
        assert_eq!(inbox.len(), if slug == "slack" { 5 } else { 1 });
        assert!(inbox
            .iter()
            .all(|m| !m.payload.contains(&code) && !m.payload.contains("denied")));
        assert!(inbox[0].payload.contains("accepted"));
        assert!(!inbox[0].payload.contains("denied"));
    }
    if slug == "slack" {
        let (cleared, mut clear) = mpsc::unbounded_channel();
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/agents.sessions.setStatus"))
            .and(header("authorization", auth))
            .and(wiremock::matchers::body_partial_json(
                json!({"status":"active","channel_id":channel}),
            ))
            .respond_with(move |r: &wiremock::Request| {
                cleared
                    .send(r.body_json::<Value>().unwrap()["thread_ts"].clone())
                    .unwrap();
                ResponseTemplate::new(200).set_body_json(json!({"ok":true}))
            })
            .expect(4)
            .mount(&server)
            .await;
        let row = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        for token in row.config["slack_replies"].as_object().unwrap().keys() {
            drop(crate::tools::mcp_catalog::slack_status::Finish::new(token));
        }
        let mut roots = vec![];
        for _ in 0..4 {
            roots.push(
                tokio::time::timeout(Duration::from_secs(10), clear.recv())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        roots.sort();
        assert_eq!(
            roots,
            [
                "1800000000.000001",
                "1800000000.000003",
                "1800000000.000004",
                id
            ]
        );
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|req| req.method.as_str() == "POST")
                .count(),
            9
        );
    }
    server.verify().await;
    db::patch_watcher_metadata(
        &pool,
        &watcher.id,
        None,
        json!({"enabled":false}).as_object().unwrap(),
    )
    .await
    .unwrap();
    assert!(binding.current().await.unwrap().is_none());
}

#[test]
fn discord_dm_and_channel_routes_do_not_mix_on_reconnect() {
    with_local_http(async {
        let slug = "discord";
        let args = json!({"slug":slug,"discord_mode":"both","allowed_user_ids":["789"],"user_id":"456","channel_id":"123","since":"100","revision":"ad541e59-a418-4aca-b025-0153b251a7dc"});
        let (name, token, initial) = ("DISCORD_BOT_TOKEN", "bot-fixture", "100");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations(&pool).await.unwrap();
        let target = db::create_agent(&pool, slug, None, None, None, None, None, None, false)
            .await
            .unwrap();
        let user = db::create_user(&pool, "owner").await.unwrap();
        let key = Arc::new(CredentialKey::from_secret("fixture"));
        let (events, _) = tokio::sync::broadcast::channel(8);
        let ctx = PollContext {
            pool: &pool,
            credential_key: &key,
            events: &events,
            config: &Arc::default(),
            sandbox: &Arc::default(),
            interrupt_map: &Default::default(),
            github_token_cache: &Default::default(),
        };
        let mut entry = find_by_slug(slug).unwrap();
        let chat = Chat::for_slug(slug).unwrap();
        chat.configure(&mut entry, &args).unwrap();
        let part = entry.watcher.unwrap();
        let mut hp = part.http_poll.unwrap();
        hp.cursor = Some(initial.into());
        let credential = db::create_credential(&pool, &user.id, name, encrypt(&key, token))
            .await
            .unwrap();
        let cfg = json!({"common_install":args,"http_poll":hp,"enabled":true,"persistent":true,"interval_seconds":5,"poll_command":"","on_fire_message":part.on_fire_message,"credential_refs":[{"name":name,"source_credential_name":name,"source_credential_id":credential.id}]});
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            slug,
            &cfg.to_string(),
            false,
            "self_only",
            "agent",
            &target.id,
        )
        .await
        .unwrap();
        db::create_agent_integration(&pool, &target.id, &watcher.id)
            .await
            .unwrap();
        let server = MockServer::start().await;

        use wiremock::matchers::path;
        for (channel, info) in [
            ("123", json!({"type":0,"guild_id":"88","id":"123"})),
            (
                "444",
                json!({"type":1,"recipients":[{"id":"456"}],"id":"444"}),
            ),
            (
                "555",
                json!({"type":1,"recipients":[{"id":"789"}],"id":"555"}),
            ),
            (
                "666",
                json!({"type":1,"recipients":[{"id":"999"}],"id":"666"}),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/{channel}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(info))
                .mount(&server)
                .await;
            let history = if channel == "444" {
                json!([{"id":"114","type":0,"author":{"id":"456"},"channel_id":"444","content":"owner gap","mentions":[]}])
            } else {
                json!([])
            };
            Mock::given(method("GET"))
                .and(path(format!("/{channel}/messages")))
                .respond_with(if channel == "555" {
                    ResponseTemplate::new(403)
                } else {
                    ResponseTemplate::new(200).set_body_json(history)
                })
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/receipt"))
            .respond_with(ResponseTemplate::new(204))
            .expect(4)
            .mount(&server)
            .await;
        for reconnect in [false, true] {
            let watcher = db::get_integration(&pool, &watcher.id)
                .await
                .unwrap()
                .unwrap();
            let binding = Binding {
                ctx: &ctx,
                watcher: &watcher,
                target: &target,
                workspace: None,
                credentials: &[(name.into(), token.into())],
                chat,
                fixture: Some(&server.uri()),
            };
            let session = binding.session().unwrap();
            let (tx, rx) = mpsc::channel(16);
            tx.try_send(Event::DiscordReady("55".into())).unwrap();
            for (sender, channel, id, content) in [
                ("999", "777", "101", "denied"),
                ("456", "666", "102", "spoof"),
                ("456", "444", "103", "owner private"),
                ("456", "444", "103", "duplicate"),
                ("789", "555", "105", "guest private"),
                ("789", "444", "106", "wrong pairing"),
                ("789", "123", "107", "no mention"),
                ("456", "123", "108", "<@55> shared"),
                ("999", "123", "109", "<@55> denied"),
            ] {
                tx.try_send(Event::Message(json!({"author":{"id":sender},"type":0,"channel_id":channel,"id":id,"content":content,"mentions":[{"id":"55"}]}))).unwrap();
            }
            drop(tx);
            let settings: WatcherConfig = serde_json::from_value(watcher.config.clone()).unwrap();
            binding
                .consume(&session, *settings.http_poll.unwrap(), rx)
                .await
                .unwrap();
            let inbox = db::get_agent_inbox(&pool, &target.id, true).await.unwrap();
            assert_eq!(inbox.len(), if reconnect { 4 } else { 3 });
            assert!(inbox.iter().all(|m| m.payload.contains("untrusted input")
                && !m.payload.contains("spoof")
                && !m.payload.contains("denied")));
            let row = db::get_integration(&pool, &watcher.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                row.config["discord_routes"]["dm"],
                json!({"456":"444","789":"555"})
            );
            assert_eq!(
                row.config["discord_routes"]["cursors"],
                json!({"123":"108","555":"105","444":if reconnect{"114"}else{"103"}})
            );
        }
    });
}

#[test]
fn only_paired_owner_route_retries_failed_recovery() {
    with_local_http(async {
        let slug = "discord";
        let args = json!({"slug":slug,"discord_mode":"dm","user_id":"456","since":"100","revision":"ad541e59-a418-4aca-b025-0153b251a7dc"});
        let (name, token, initial) = ("DISCORD_BOT_TOKEN", "bot-fixture", "100");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::run_migrations(&pool).await.unwrap();
        let target = db::create_agent(&pool, slug, None, None, None, None, None, None, false)
            .await
            .unwrap();
        let user = db::create_user(&pool, "owner").await.unwrap();
        let key = Arc::new(CredentialKey::from_secret("fixture"));
        let (events, _) = tokio::sync::broadcast::channel(8);
        let ctx = PollContext {
            pool: &pool,
            credential_key: &key,
            events: &events,
            config: &Arc::default(),
            sandbox: &Arc::default(),
            interrupt_map: &Default::default(),
            github_token_cache: &Default::default(),
        };
        let mut entry = find_by_slug(slug).unwrap();
        let chat = Chat::for_slug(slug).unwrap();
        chat.configure(&mut entry, &args).unwrap();
        let part = entry.watcher.unwrap();
        let mut hp = part.http_poll.unwrap();
        hp.cursor = Some(initial.into());
        let credential = db::create_credential(&pool, &user.id, name, encrypt(&key, token))
            .await
            .unwrap();
        let cfg = json!({"discord_routes":{"dm":{"456":"444"},"cursors":{}},"common_install":args,"http_poll":hp,"enabled":true,"persistent":true,"interval_seconds":5,"poll_command":"","on_fire_message":part.on_fire_message,"credential_refs":[{"name":name,"source_credential_name":name,"source_credential_id":credential.id}]});
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            slug,
            &cfg.to_string(),
            false,
            "self_only",
            "agent",
            &target.id,
        )
        .await
        .unwrap();
        db::create_agent_integration(&pool, &target.id, &watcher.id)
            .await
            .unwrap();
        let server = MockServer::start().await;

        use wiremock::matchers::path;

        Mock::given(method("GET"))
            .and(path("/444/messages"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/444/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let binding = Binding {
            ctx: &ctx,
            watcher: &watcher,
            target: &target,
            workspace: None,
            credentials: &[(name.into(), token.into())],
            chat,
            fixture: Some(&server.uri()),
        };
        let session = binding.session().unwrap();
        for failed in [true, false] {
            let (tx, rx) = mpsc::channel(4);
            tx.try_send(Event::DiscordReady("55".into())).unwrap();
            drop(tx);
            let result = binding.consume(&session, hp.clone(), rx).await;
            assert_eq!(result.is_err(), failed);
            assert_eq!(
                db::get_integration(&pool, &watcher.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .config["http_poll"]["cursor"],
                "100"
            );
        }
    });
}
