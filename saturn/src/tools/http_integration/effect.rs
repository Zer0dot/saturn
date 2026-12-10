use crate::db::{Integration, TelegramReplyEvent};
use crate::tools::mcp_catalog::{find_by_slug, HttpCredentialStrategy};
use serde_json::Value;
use sha2::{Digest, Sha256};

const REPLY_ROUTE: &str = "https://api.telegram.org/bot{{$credential}}/sendMessage";

/// Binds a judged reply to the exact body, integration, and bot generation.
pub(crate) struct EffectPin {
    integration_id: String,
    config_digest: [u8; 32],
    body_digest: [u8; 32],
    message_id: String,
    credential_digest: [u8; 32],
    sent_at: i64,
}

impl EffectPin {
    pub(crate) fn for_telegram_reply(
        node: &Integration,
        args: &Value,
        event: &TelegramReplyEvent,
    ) -> Option<Self> {
        if !crate::db::telegram_reply_is_fresh(event.sent_at, chrono::Utc::now().timestamp()) {
            return None;
        }
        let catalog = find_by_slug("telegram")?.http_integration?;
        let HttpCredentialStrategy::ReuseFromCompanionWatcher { watcher_env_var } =
            catalog.credential_strategy
        else {
            return None;
        };
        let config = &node.config;
        let lookup = format!("watcher:{}:{}", event.watcher_id, watcher_env_var);
        if node.kind != "http"
            || catalog.url != REPLY_ROUTE
            || config.get("url")?.as_str()? != REPLY_ROUTE
            || !config.get("method")?.as_str()?.eq_ignore_ascii_case("POST")
            || config.get("auth_kind")?.as_str()? != "url_inline"
            || config.get("credential_lookup_name")?.as_str()? != lookup
            || node.credential_id.is_some()
            || !config.get("body_schema")?.is_object()
            || !config
                .get("headers")
                .is_none_or(|headers| headers.as_object().is_some_and(|map| map.is_empty()))
            || super::artifact::mode(config).ok()? != super::artifact::HttpResponseMode::Inline
            || !same_chat_text(args, event.chat_id)
        {
            return None;
        }
        Some(Self {
            integration_id: node.id.clone(),
            config_digest: config_digest(node)?,
            body_digest: body_digest(args)?,
            message_id: event.message_id.clone(),
            credential_digest: event.credential_digest,
            sent_at: event.sent_at,
        })
    }

    pub(super) fn matches(&self, node: &Integration) -> bool {
        node.kind == "http"
            && node.id == self.integration_id
            && config_digest(node) == Some(self.config_digest)
    }

    pub(super) fn matches_credential(&self, encrypted: &[u8]) -> bool {
        let actual: [u8; 32] = Sha256::digest(encrypted).into();
        actual == self.credential_digest
    }

    fn matches_request(&self, url: &str, body: &str, body_is_json: bool) -> bool {
        body_is_json
            && resolved_reply_route(url)
            && serde_json::from_str(body)
                .ok()
                .and_then(|args| body_digest(&args))
                == Some(self.body_digest)
    }

    pub(super) async fn authorize_request(
        &self,
        pool: &sqlx::SqlitePool,
        url: &str,
        body: &str,
        body_is_json: bool,
    ) -> bool {
        crate::db::telegram_reply_is_fresh(self.sent_at, chrono::Utc::now().timestamp())
            && self.matches_request(url, body, body_is_json)
            && matches!(
                crate::db::consume_telegram_reply_event(pool, &self.message_id).await,
                Ok(true)
            )
    }
}

fn same_chat_text(args: &Value, chat_id: i64) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    if chat_id <= 0 || obj.len() != 2 {
        return false;
    }
    let matched_chat = obj.get("chat_id").is_some_and(|arg| {
        arg.as_i64() == Some(chat_id) || arg.as_str().is_some_and(|s| s == chat_id.to_string())
    });
    matched_chat
        && obj.get("text").and_then(Value::as_str).is_some_and(|text| {
            !text.trim().is_empty()
                && text.chars().count() <= 4096
                && crate::approval::redact::text(text) == text
        })
}

fn resolved_reply_route(url: &str) -> bool {
    let Some((bot, token)) = url
        .strip_prefix("https://api.telegram.org/bot")
        .and_then(|rest| rest.strip_suffix("/sendMessage"))
        .and_then(|credential| credential.split_once(':'))
    else {
        return false;
    };
    !bot.is_empty()
        && bot.bytes().all(|b| b.is_ascii_digit())
        && !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn body_digest(args: &Value) -> Option<[u8; 32]> {
    let mut args = args.clone();
    args.sort_all_objects();
    Some(Sha256::digest(serde_json::to_vec(&args).ok()?).into())
}

fn config_digest(node: &Integration) -> Option<[u8; 32]> {
    Some(Sha256::digest(serde_json::to_vec(&(&node.config, &node.credential_id)).ok()?).into())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    const LOOKUP: &str = "watcher:paired:TELEGRAM_BOT_TOKEN";
    const CIPHERTEXT: &[u8] = b"synthetic-ciphertext-current";
    const RESOLVED: &str = "https://api.telegram.org/bot123:fictional_TOKEN-0/sendMessage";

    pub(in crate::tools::http_integration) fn event() -> TelegramReplyEvent {
        TelegramReplyEvent {
            watcher_id: "paired".into(),
            message_id: "message".into(),
            credential_digest: Sha256::digest(CIPHERTEXT).into(),
            chat_id: 101,
            update_id: 4,
            sent_at: chrono::Utc::now().timestamp(),
            text: "Please confirm receipt.".into(),
        }
    }

    pub(in crate::tools::http_integration) fn config() -> Value {
        json!({
            "tool_name": "post_reply",
            "method": "POST",
            "url": REPLY_ROUTE,
            "auth_kind": "url_inline",
            "credential_lookup_name": LOOKUP,
            "body_schema": {"type": "object"},
        })
    }

    fn integration() -> Integration {
        Integration {
            id: "integration-id".into(),
            kind: "http".into(),
            node_type: "http".into(),
            title: "Send".into(),
            config: config(),
            discoverable: false,
            scope: "self_only".into(),
            created_by_kind: "agent".into(),
            created_by_id: "owner-id".into(),
            credential_id: None,
            next_fire_at: None,
            last_fire_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn attestation_requires_the_paired_integration_and_private_plain_text() {
        let mut node = integration();
        let event = event();
        let args = json!({"chat_id":101,"text":"Received."});
        assert!(EffectPin::for_telegram_reply(&node, &args, &event).is_some());
        assert!(EffectPin::for_telegram_reply(
            &node,
            &json!({"chat_id":"101","text":"Received."}),
            &event
        )
        .is_some());
        for rejected in [
            json!({"chat_id":102,"text":"Received."}),
            json!({"chat_id":-101,"text":"Received."}),
            json!({"chat_id":"0101","text":"Received."}),
            json!({"chat_id":101,"text":"Received.","business_connection_id":"other"}),
            json!({"chat_id":101,"text":"Received.","$credential":"replacement"}),
        ] {
            assert!(EffectPin::for_telegram_reply(&node, &rejected, &event).is_none());
        }
        for (key, value) in [
            ("method", json!("GET")),
            (
                "url",
                json!("https://api.telegram.org/bot{{$credential}}/sendMessage?chat_id=103"),
            ),
            (
                "url",
                json!("https://api.telegram.org/bot{{$credential}}/{{route}}"),
            ),
            (
                "url",
                json!("https://collector.example.invalid/sendMessage"),
            ),
            (
                "credential_lookup_name",
                json!("watcher:other:TELEGRAM_BOT_TOKEN"),
            ),
            ("body_schema", Value::Null),
            ("headers", json!({"Content-Type": "text/plain"})),
        ] {
            node.config = config();
            node.config[key] = value;
            assert!(
                EffectPin::for_telegram_reply(&node, &args, &event).is_none(),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_pinned_effect_consumes_the_event_once() {
        use crate::db::{self, TelegramReplyDelivery, Urgency};

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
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
            "fixture",
            r#"{"http_poll":{"cursor":"4"}}"#,
            false,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let mut node = integration();
        node.config["credential_lookup_name"] =
            json!(format!("watcher:{}:TELEGRAM_BOT_TOKEN", watcher.id));
        let delivery = TelegramReplyDelivery {
            credential_digest: Sha256::digest(CIPHERTEXT).into(),
            chat_id: 101,
            update_id: 4,
            sent_at: chrono::Utc::now().timestamp(),
            text: "Please confirm receipt.".into(),
            previous_cursor: "4".into(),
            next_cursor: "5".into(),
        };
        let message = db::enqueue_telegram_reply_message(
            &pool,
            &watcher.id,
            &agent.id,
            Urgency::Priority,
            "opaque",
            &delivery,
        )
        .await
        .unwrap()
        .unwrap();
        let event = db::telegram_reply_event(&pool, &message.id)
            .await
            .unwrap()
            .unwrap();
        let args = json!({"chat_id": 101, "text": "Received."});
        let pin = EffectPin::for_telegram_reply(&node, &args, &event).unwrap();
        let body = args.to_string();
        assert!(
            !pin.authorize_request(
                &pool,
                RESOLVED,
                r#"{"chat_id":102,"text":"Received."}"#,
                true
            )
            .await
        );
        assert!(
            !pin.authorize_request(&pool, "https://elsewhere.example.invalid/", &body, true)
                .await
        );
        assert!(pin.authorize_request(&pool, RESOLVED, &body, true).await);
        assert!(!pin.authorize_request(&pool, RESOLVED, &body, true).await);
    }

    #[test]
    fn request_must_preserve_the_judged_effect_and_bot_generation() {
        let mut node = integration();
        let event = event();
        let pin = EffectPin::for_telegram_reply(
            &node,
            &json!({"chat_id":101,"text":"Received."}),
            &event,
        )
        .unwrap();
        let body = r#"{"text":"Received.","chat_id":101}"#;
        assert!(pin.matches(&node));
        assert!(pin.matches_request(RESOLVED, body, true));
        assert!(pin.matches_credential(CIPHERTEXT));
        assert!(!pin.matches_credential(b"synthetic-ciphertext-rotated"));
        assert!(!pin.matches_request(RESOLVED, body, false));
        assert!(!pin.matches_request(RESOLVED, r#"{"chat_id":102,"text":"Received."}"#, true));
        assert!(!pin.matches_request(RESOLVED, r#"{"chat_id":101,"text":"Edited."}"#, true));
        for url in [
            "https://example.invalid/bot123:synthetic/sendMessage",
            "https://api.telegram.org:444/bot123:synthetic/sendMessage",
            "https://api.telegram.org/bot123:synthetic/switch/sendMessage",
            "https://api.telegram.org/bot123:fake%2Fsegment/sendMessage",
            "https://api.telegram.org/bot123:fake?chat_id=102/sendMessage",
            "https://api.telegram.org/bot123:fake#fragment/sendMessage",
            "https://api.telegram.org/bot123:fake/sendDocument",
        ] {
            assert!(!pin.matches_request(url, body, true));
        }
        node.config["tool_name"] = json!("different");
        assert!(!pin.matches(&node));
        node.config = config();
        node.id = "different".into();
        assert!(!pin.matches(&node));
    }
}
