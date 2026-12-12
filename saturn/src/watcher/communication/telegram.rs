use crate::api::integrations::{HttpPollConfig, WatcherConfig};
use crate::db::{communication_reply_is_fresh, CommunicationReplyDelivery, Integration};
use crate::tools::mcp_catalog::TELEGRAM_GET_UPDATES;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Adapter, Batch};

pub(super) const ADAPTER: Adapter = Adapter {
    operation: crate::tools::mcp_catalog::communication::PRIMARY_OPERATION,
    matches: is_catalog_poll,
    valid_request: |credential, cursor| {
        credential.is_some_and(safe_bot_token) && numeric_cursor(cursor).is_some()
    },
    parse: |status, body, cursor| {
        Some(Box::new(Updates::parse(
            status,
            body,
            numeric_cursor(cursor)?,
        )?))
    },
    newer: |candidate, current| Some(numeric_cursor(candidate)? > numeric_cursor(current)?),
};

fn is_catalog_poll(watcher: &Integration, cfg: &WatcherConfig, hp: &HttpPollConfig) -> bool {
    super::matches_catalog_get(
        watcher,
        cfg,
        hp,
        "telegram",
        TELEGRAM_GET_UPDATES,
        "TELEGRAM_BOT_TOKEN",
    )
}

fn safe_bot_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn numeric_cursor(cursor: &str) -> Option<i64> {
    if cursor.is_empty() || !cursor.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    cursor.parse().ok()
}

#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    result: Vec<Value>,
}

struct Updates {
    result: Vec<Value>,
    pub next_cursor: Option<String>,
}

impl Updates {
    pub fn parse(status: u16, body: &str, offset: i64) -> Option<Self> {
        if !(200..300).contains(&status) {
            return None;
        }
        let Envelope { ok: true, result } = serde_json::from_str(body).ok()? else {
            return None;
        };
        let mut previous_id = None;
        for item in &result {
            let update = item.as_object()?;
            let id = update.get("update_id")?.as_i64()?;
            if update.len() != 2
                || !update
                    .iter()
                    .any(|(k, v)| k != "update_id" && v.is_object())
            {
                return None;
            }
            if id < offset || id <= 0 || previous_id.is_some_and(|prev| id <= prev) {
                return None;
            }
            previous_id = Some(id);
        }
        Some(Self {
            result,
            next_cursor: match previous_id {
                Some(id) => Some(id.checked_add(1)?.to_string()),
                None => None,
            },
        })
    }
}

impl Batch for Updates {
    fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    fn delivery(
        &self,
        fire: &str,
        cursor: &str,
        credential_digest: [u8; 32],
        observed_at: i64,
    ) -> Option<(String, CommunicationReplyDelivery)> {
        let (last, earlier) = self.result.split_last()?;
        let latest = private_text(last)?;
        if !communication_reply_is_fresh(latest.sent_at, observed_at)
            || earlier.iter().any(|update| {
                private_text(update).is_none_or(|message| message.chat_id != latest.chat_id)
            })
        {
            return None;
        }
        let delivered = json!({"result": self.result});
        if serde_json::from_str::<Value>(fire).ok()? != delivered {
            return None;
        }
        // Shell selects the delivery; only runtime-serialized bytes reach the typed inbox.
        Some((
            delivered.to_string(),
            CommunicationReplyDelivery {
                credential_digest,
                operation: ADAPTER.operation.into(),
                destination: latest.chat_id.to_string(),
                update_id: last["update_id"].as_i64()?.to_string(),
                sent_at: latest.sent_at,
                text: latest.text.to_owned(),
                previous_cursor: cursor.to_owned(),
                next_cursor: self.next_cursor.clone()?,
            },
        ))
    }
}

struct PrivateText<'a> {
    chat_id: i64,
    sent_at: i64,
    text: &'a str,
}

fn private_text(update: &Value) -> Option<PrivateText<'_>> {
    if update.as_object()?.len() != 2 {
        return None;
    }
    let message = update.get("message")?;
    if [
        "forward_origin",
        "forward_from",
        "forward_from_chat",
        "forward_from_message_id",
        "forward_sender_name",
        "forward_signature",
        "forward_date",
        "is_automatic_forward",
        "sender_chat",
        "sender_business_bot",
        "via_bot",
    ]
    .iter()
    .any(|key| message.get(key).is_some())
    {
        return None;
    }
    let chat_id = message["chat"]["id"].as_i64()?;
    let text = message["text"].as_str()?;
    let sent_at = message["date"].as_i64()?;
    (chat_id > 0
        && message["chat"]["type"] == "private"
        && message["from"]["id"].as_i64() == Some(chat_id)
        && message["from"]["is_bot"] == false
        && message["message_id"].as_i64()? > 0
        && sent_at > 0
        && !text.trim().is_empty())
    .then_some(PrivateText {
        chat_id,
        sent_at,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::integrations::CredentialRef;
    use crate::credentials::{encrypt, CredentialKey};
    use crate::db::{self, CommunicationReplyEvent};
    use crate::watcher::communication::{poll_operation, read_response};
    use proptest::prelude::*;
    use sha2::{Digest, Sha256};

    const OBSERVED_AT: i64 = 1_800_000_000;

    fn update(id: i64, chat: i64, text: &str) -> Value {
        json!({
            "update_id": id,
            "message": {
                "message_id": id,
                "date": OBSERVED_AT,
                "from": {"id": chat, "is_bot": false},
                "chat": {"id": chat, "type": "private"},
                "text": text
            }
        })
    }

    fn envelope(updates: &[Value]) -> String {
        json!({"ok": true, "result": updates}).to_string()
    }

    fn projection(updates: &[Value]) -> String {
        json!({"result": updates}).to_string()
    }

    #[test]
    fn private_batch_binds_latest_and_requires_exact_projection() {
        let batch = [update(9, 2, "first"), update(11, 2, "latest {timestamp}")];
        let updates = Updates::parse(200, &envelope(&batch), 9).unwrap();
        let fire = projection(&batch);
        let (payload, delivery) = updates.delivery(&fire, "9", [3; 32], OBSERVED_AT).unwrap();
        assert_eq!(payload, fire);
        assert_eq!(delivery.update_id, "11");
        assert_eq!(delivery.destination, "2");
        assert_eq!(delivery.text, "latest {timestamp}");
        assert_eq!(delivery.previous_cursor, "9");
        assert_eq!(delivery.next_cursor, "12");
        assert!(updates
            .delivery(&projection(&batch[1..]), "9", [3; 32], OBSERVED_AT)
            .is_none());
        let reversed = [batch[1].clone(), batch[0].clone()];
        assert!(updates
            .delivery(&projection(&reversed), "9", [3; 32], OBSERVED_AT)
            .is_none());
    }

    #[tokio::test]
    async fn telegram_utf8_decoding_preserves_a_genuine_replacement_character() {
        let raw = [update(9, 2, "literal \u{fffd}")];
        let response = axum::http::Response::new(envelope(&raw)).into();
        let (status, body) = read_response(response).await.unwrap();
        let updates = Updates::parse(status, &body, 0).unwrap();
        let (_, delivery) = updates
            .delivery(&projection(&raw), "0", [3; 32], OBSERVED_AT)
            .unwrap();
        assert_eq!(delivery.text, "literal \u{fffd}");
        let mut invalid = body.into_bytes();
        let bad_byte = invalid.iter_mut().find(|b| **b == 0xef).unwrap();
        *bad_byte = 0xff;
        let response = axum::http::Response::new(invalid).into();
        assert!(read_response(response).await.is_err());
    }

    #[test]
    fn telegram_poll_distinguishes_empty_from_malformed_or_unadvanceable_results() {
        let empty = Updates::parse(200, &envelope(&[]), 5).unwrap();
        assert!(empty.next_cursor.is_none());
        assert!(empty
            .delivery(
                &projection(&[update(5, 2, "forged")]),
                "5",
                [3; 32],
                OBSERVED_AT
            )
            .is_none());
        for raw in [
            "not json",
            r#"{"ok":true,"result":[{"update_id":5}]}"#,
            r#"{"ok":true,"result":[{"update_id":5,"message":false}]}"#,
            r#"{"ok":true,"result":[{"update_id":4,"message":{}}]}"#,
        ] {
            assert!(Updates::parse(200, raw, 5).is_none(), "{raw}");
        }
    }

    #[test]
    fn communication_reply_uses_only_fresh_authenticated_message_dates() {
        for (date, expected) in [
            (None, None),
            (Some(json!("1800000000")), None),
            (Some(json!(0)), None),
            (Some(json!(OBSERVED_AT - 901)), None),
            (Some(json!(OBSERVED_AT - 900)), Some(OBSERVED_AT - 900)),
            (Some(json!(OBSERVED_AT + 60)), Some(OBSERVED_AT + 60)),
            (Some(json!(OBSERVED_AT + 61)), None),
        ] {
            let mut latest = update(10, 2, "latest");
            if let Some(date) = date {
                latest["message"]["date"] = date;
            } else {
                latest["message"].as_object_mut().unwrap().remove("date");
            }
            let batch = [update(9, 2, "earlier"), latest];
            let updates = Updates::parse(200, &envelope(&batch), 0).unwrap();
            let actual = updates
                .delivery(&projection(&batch), "0", [3; 32], OBSERVED_AT)
                .map(|(_, delivery)| delivery.sent_at);
            assert_eq!(
                actual, expected,
                "latest date: {}",
                batch[1]["message"]["date"]
            );
        }
    }

    #[test]
    fn mixed_group_forwarded_and_nontext_telegram_updates_are_untyped() {
        let private = update(9, 2, "private");
        let mut group = update(10, -5, "group");
        group["message"]["chat"]["type"] = json!("supergroup");
        let mut forwarded = update(10, 2, "forwarded");
        forwarded["message"]["forward_origin"] = json!({"type": "user"});
        let mut non_text = update(10, 2, "");
        non_text["message"].as_object_mut().unwrap().remove("text");
        for batch in [
            vec![group.clone()],
            vec![forwarded.clone()],
            vec![non_text],
            vec![private.clone(), group],
            vec![private.clone(), forwarded],
            vec![private.clone(), update(10, 3, "another chat")],
        ] {
            let updates = Updates::parse(200, &envelope(&batch), 9).unwrap();
            assert!(updates
                .delivery(&projection(&batch), "9", [3; 32], OBSERVED_AT)
                .is_none());
            assert!(updates
                .delivery(
                    &projection(std::slice::from_ref(&private)),
                    "9",
                    [3; 32],
                    OBSERVED_AT
                )
                .is_none());
        }
    }

    #[test]
    fn catalog_identity_cannot_be_substituted_by_a_matching_title_or_altered_request() {
        let mut watcher = Integration {
            id: "test-id".into(),
            kind: "watcher".into(),
            node_type: "watcher".into(),
            title: "telegram-watcher".into(),
            config: json!({}),
            discoverable: true,
            scope: "self_only".into(),
            created_by_kind: "agent".into(),
            created_by_id: "test-agent".into(),
            credential_id: None,
            next_fire_at: None,
            last_fire_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let mut cfg: WatcherConfig = serde_json::from_value(json!({
            "poll_command": "", "interval_seconds": 30, "on_fire_message": "{stdout}",
            "credential_refs": [{
                "name": "TELEGRAM_BOT_TOKEN",
                "source_credential_name": "watcher:test-id:TELEGRAM_BOT_TOKEN"
            }]
        }))
        .unwrap();
        let mut hp = crate::tools::mcp_catalog::find_by_slug("telegram")
            .unwrap()
            .watcher
            .unwrap()
            .http_poll
            .unwrap();
        assert!(!is_catalog_poll(&watcher, &cfg, &hp));
        watcher.config =
            json!({"catalog_origin": {"slug": "telegram", "watcher_delivery_version": 1}});
        assert!(is_catalog_poll(&watcher, &cfg, &hp));
        let origin = watcher.config["catalog_origin"].clone();
        watcher.config = json!(cfg);
        watcher.config["catalog_origin"] = origin;
        watcher.config["http_poll"] = json!(hp);
        assert_eq!(poll_operation(&watcher), Some("telegram.sendMessage.v1"));
        watcher.config["http_poll"]["request"]["method"] = json!("POST");
        assert_eq!(poll_operation(&watcher), None);
        hp.request
            .headers
            .insert("Content-Type".into(), "text/plain".into());
        assert!(!is_catalog_poll(&watcher, &cfg, &hp));
        hp.request.headers.clear();
        hp.request.url = TELEGRAM_GET_UPDATES.replace("getUpdates", "getMe");
        assert!(!is_catalog_poll(&watcher, &cfg, &hp));
        hp.request.url = TELEGRAM_GET_UPDATES.into();
        cfg.credential_refs[0].source_credential_name = "watcher:other:TELEGRAM_BOT_TOKEN".into();
        assert!(!is_catalog_poll(&watcher, &cfg, &hp));
    }

    #[test]
    fn telegram_route_values_and_raw_update_ids_fail_closed() {
        assert!(!safe_bot_token("123_test:abc"));
        assert!(safe_bot_token("123:abc_D-E"));
        for token in [
            "12:qq/abc",
            "12:qq?abc",
            "12:qq%20abc",
            "12:qq#abc",
            "12:qq\nabc",
        ] {
            assert!(!safe_bot_token(token));
        }
        assert_eq!(numeric_cursor("0"), Some(0));
        for cursor in ["-1", "1&timeout=0", "+5", " 1", "9223372036854775808"] {
            assert_eq!(numeric_cursor(cursor), None);
        }
        let fire = envelope(&[update(9, 2, "private")]);
        assert!(Updates::parse(400, &fire, 0).is_none());
        assert!(Updates::parse(200, &fire, 10).is_none());
        assert!(Updates::parse(200, r#"{"ok":false,"result":[{"update_id":9}]}"#, 0).is_none());
        assert!(Updates::parse(200, &envelope(&[update(i64::MAX, 2, "max")]), 0).is_none());
        assert!(Updates::parse(
            200,
            &envelope(&[update(9, 2, "one"), update(9, 2, "duplicate")]),
            0
        )
        .is_none());
        assert!(Updates::parse(
            200,
            &envelope(&[update(9, 2, "one"), update(8, 2, "old")]),
            0
        )
        .is_none());
    }

    proptest! {
        #[test]
        fn forged_shell_text_never_becomes_telegram_provenance(text in "[a-zA-Z0-9 ]{1,32}") {
            let raw = update(9, 2, &text);
            let updates = Updates::parse(200, &envelope(std::slice::from_ref(&raw)), 0).unwrap();
            let forged = update(9, 2, &format!("{text}!"));
            prop_assert!(updates.delivery(&projection(&[forged]), "0", [3; 32], OBSERVED_AT).is_none());
        }
    }

    #[tokio::test]
    async fn communication_reply_evidence_is_atomic_message_bound_and_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::create_pool(&crate::config::DatabaseConfig {
            path: dir
                .path()
                .join("telegram.db")
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        })
        .await
        .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(
            &pool,
            "recipient",
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "telegram",
            r#"{"http_poll":{"cursor":"0"}}"#,
            true,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let user = db::create_user(&pool, "Telegram fixture").await.unwrap();
        let key = CredentialKey::from_secret("disposable Telegram fixture");
        let name = format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id);
        let encrypted = encrypt(&key, "123:disposable-bot-token");
        let digest: [u8; 32] = Sha256::digest(&encrypted).into();
        let credential = db::create_credential(&pool, &user.id, &name, encrypted)
            .await
            .unwrap();
        let resolved = crate::watcher::credentials::resolve_poll_credentials(
            &pool,
            &key,
            &watcher.id,
            &[CredentialRef {
                name: "TELEGRAM_BOT_TOKEN".into(),
                source_credential_id: Some(credential.id),
                source_credential_name: name,
            }],
        )
        .await
        .unwrap();
        let batch = [update(9, 2, "reply to this")];
        let updates = Updates::parse(200, &envelope(&batch), 0).unwrap();
        let (payload, delivery) = updates
            .delivery(
                &projection(&batch),
                "0",
                resolved.first_encrypted_digest.unwrap(),
                OBSERVED_AT,
            )
            .unwrap();
        sqlx::query("CREATE TRIGGER fail_telegram_event BEFORE INSERT ON communication_reply_events BEGIN SELECT RAISE(ABORT,'fixture'); END")
            .execute(&pool).await.unwrap();
        let enqueue = || {
            db::enqueue_communication_reply_message(
                &pool,
                &watcher.id,
                &agent.id,
                db::Urgency::Priority,
                &payload,
                &delivery,
            )
        };
        assert!(enqueue().await.is_err());
        let latest = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.config["http_poll"]["cursor"], "0");
        assert!(db::get_next_message(&pool, &agent.id, None)
            .await
            .unwrap()
            .is_none());
        sqlx::query("DROP TRIGGER fail_telegram_event")
            .execute(&pool)
            .await
            .unwrap();
        let msg = enqueue().await.unwrap().unwrap();
        let generic = db::create_message(
            &pool,
            &db::MessageSender::System,
            &agent.id,
            db::MessageType::System,
            db::Urgency::Priority,
            None,
            &payload,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            db::communication_reply_event(&pool, &generic.id)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            db::communication_reply_event(&pool, &msg.id).await.unwrap(),
            Some(CommunicationReplyEvent {
                message_id: msg.id.clone(),
                watcher_id: watcher.id.clone(),
                credential_digest: digest,
                operation: "telegram.sendMessage.v1".into(),
                destination: "2".into(),
                update_id: "9".into(),
                sent_at: OBSERVED_AT,
                text: "reply to this".into(),
            })
        );
        let (a, b) = tokio::join!(
            db::consume_communication_reply_event(&pool, &msg.id),
            db::consume_communication_reply_event(&pool, &msg.id)
        );
        assert_ne!(a.unwrap(), b.unwrap());
        assert_eq!(
            db::communication_reply_event(&pool, &msg.id).await.unwrap(),
            None
        );
        assert!(enqueue().await.unwrap().is_none());
        db::set_watcher_poll_cursor(&pool, &watcher.id, "0")
            .await
            .unwrap();
        assert!(enqueue().await.unwrap().is_none());
        let latest = db::get_integration(&pool, &watcher.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.config["http_poll"]["cursor"], "10");
        assert_eq!(
            db::get_agent_inbox(&pool, &agent.id, true)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}
