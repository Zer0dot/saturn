use super::communication_grants::{self, GrantError};
use crate::db::{CommunicationReplyEvent, Integration};
use crate::tools::mcp_catalog::communication::Operation;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Binds a judged reply to the exact body, integration, and bot generation.
pub(crate) struct EffectPin {
    operation: &'static Operation,
    integration_id: String,
    config_digest: [u8; 32],
    body_digest: [u8; 32],
    credential_digest: [u8; 32],
    consent: Consent,
}

enum Consent {
    Reply {
        message_id: String,
        sent_at: i64,
    },
    Connector {
        agent_id: String,
        revision: [u8; 16],
    },
}

impl EffectPin {
    pub(crate) fn for_communication_reply(
        node: &Integration,
        args: &Value,
        event: &CommunicationReplyEvent,
    ) -> Option<Self> {
        if !crate::db::communication_reply_is_fresh(event.sent_at, chrono::Utc::now().timestamp()) {
            return None;
        }
        let (operation, watcher) = canonical_communication_sender(node)?;
        let (destination, _) = operation.project(args)?;
        if operation.id != event.operation
            || destination != event.destination
            || watcher != event.watcher_id
        {
            return None;
        }
        Some(Self {
            operation,
            integration_id: node.id.clone(),
            config_digest: config_digest(node)?,
            body_digest: body_digest(args)?,
            credential_digest: event.credential_digest,
            consent: Consent::Reply {
                message_id: event.message_id.clone(),
                sent_at: event.sent_at,
            },
        })
    }

    pub(crate) async fn for_communication_connector(
        pool: &sqlx::SqlitePool,
        agent_id: &str,
        node: &Integration,
        args: &Value,
    ) -> Result<Option<Self>, GrantError> {
        let Some((operation, _)) = canonical_communication_sender(node) else {
            return Ok(None);
        };
        if operation.project(args).is_none() {
            return Ok(None);
        }
        let Some(grant) = communication_grants::load(pool, node).await? else {
            return Ok(None);
        };
        if !communication_grants::attached(pool, agent_id, &node.id).await?
            || communication_grants::credential_digest(pool, node).await?
                != Some(grant.credential_digest)
        {
            return Ok(None);
        }
        Ok(Some(Self {
            operation,
            integration_id: node.id.clone(),
            config_digest: config_digest(node).ok_or(GrantError::Storage)?,
            body_digest: body_digest(args).ok_or(GrantError::Storage)?,
            credential_digest: grant.credential_digest,
            consent: Consent::Connector {
                agent_id: agent_id.to_string(),
                revision: grant.revision,
            },
        }))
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
            && self.operation.matches_url(url)
            && serde_json::from_str(body)
                .ok()
                .and_then(|args| body_digest(&args))
                == Some(self.body_digest)
    }

    pub(super) async fn authorize_request(
        &self,
        pool: &sqlx::SqlitePool,
        node: &Integration,
        url: &str,
        body: &str,
        body_is_json: bool,
    ) -> bool {
        if !self.matches(node) || !self.matches_request(url, body, body_is_json) {
            return false;
        }
        match &self.consent {
            Consent::Reply {
                message_id,
                sent_at,
            } => {
                crate::db::communication_reply_is_fresh(*sent_at, chrono::Utc::now().timestamp())
                    && matches!(
                        crate::db::consume_communication_reply_event(pool, message_id).await,
                        Ok(true)
                    )
            }
            Consent::Connector { agent_id, revision } => {
                matches!(communication_grants::load(pool, node).await, Ok(Some(grant)) if grant.revision == *revision)
                    && matches!(
                        communication_grants::attached(pool, agent_id, &node.id).await,
                        Ok(true)
                    )
            }
        }
    }
}

pub(super) fn canonical_communication_sender(
    node: &Integration,
) -> Option<(&'static Operation, &str)> {
    let operation = Operation::for_url(node.config.get("url")?.as_str()?)?;
    let config = &node.config;
    if node.kind != "http"
        || !config.get("method")?.as_str()?.eq_ignore_ascii_case("POST")
        || config.get("auth_kind")?.as_str()? != "url_inline"
        || node.credential_id.is_some()
        || !config.get("body_schema")?.is_object()
        || !config
            .get("headers")
            .is_none_or(|headers| headers.as_object().is_some_and(|map| map.is_empty()))
        || super::artifact::mode(config).ok()? != super::artifact::HttpResponseMode::Inline
    {
        return None;
    }
    let lookup = config.get("credential_lookup_name")?.as_str()?;
    let (watcher, env) = lookup.strip_prefix("watcher:")?.split_once(':')?;
    (env == operation.watcher_env && !watcher.is_empty()).then_some((operation, watcher))
}

pub(crate) fn communication_text<'a>(
    node: &Integration,
    args: &'a Value,
) -> Option<(String, &'a str)> {
    canonical_communication_sender(node)?.0.project(args)
}

fn body_digest(args: &Value) -> Option<[u8; 32]> {
    let mut args = args.clone();
    args.sort_all_objects();
    Some(Sha256::digest(serde_json::to_vec(&args).ok()?).into())
}

pub(super) fn config_digest(node: &Integration) -> Option<[u8; 32]> {
    Some(
        Sha256::digest(
            serde_json::to_vec(&(
                canonical_communication_sender(node)?.0.id,
                &node.config,
                &node.credential_id,
            ))
            .ok()?,
        )
        .into(),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn room_post_pin_cannot_authorize_a_different_operation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = crate::db::create_agent(
            &pool,
            "room sender",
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
        let (node, _) = communication_grants::fixture_for(&pool, &agent.id, "send", true).await;
        communication_grants::put(&pool, &node.id).await.unwrap();
        let args = json!({"room":"ops","message":"Received."});
        let pin = EffectPin::for_communication_connector(&pool, &agent.id, &node, &args)
            .await
            .unwrap()
            .unwrap();
        let url = "https://inbox.example.invalid/fictional/post";
        let body = args.to_string();
        assert!(pin.authorize_request(&pool, &node, url, &body, true).await);
        assert!(
            !pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
        assert!(
            !pin.authorize_request(
                &pool,
                &node,
                url,
                &json!({"room":"other","message":"Received."}).to_string(),
                true
            )
            .await
        );
        for args in [
            json!({"chat_id":101,"text":"Received."}),
            json!({"room":"ops","message":"Received.","action":"delete"}),
        ] {
            assert!(
                EffectPin::for_communication_connector(&pool, &agent.id, &node, &args)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        communication_grants::delete(&pool, &node.id).await.unwrap();
        assert!(!pin.authorize_request(&pool, &node, url, &body, true).await);
    }

    use crate::tools::mcp_catalog::communication::SEND_URL as REPLY_ROUTE;
    const LOOKUP: &str = "watcher:paired:TELEGRAM_BOT_TOKEN";
    const CIPHERTEXT: &[u8] = b"synthetic-ciphertext-current";
    const RESOLVED: &str = "https://api.telegram.org/bot123:fictional_TOKEN-0/sendMessage";

    pub(in crate::tools::http_integration) fn event() -> CommunicationReplyEvent {
        CommunicationReplyEvent {
            watcher_id: "paired".into(),
            message_id: "message".into(),
            credential_digest: Sha256::digest(CIPHERTEXT).into(),
            destination: "101".into(),
            operation: crate::tools::mcp_catalog::communication::PRIMARY_OPERATION.into(),
            update_id: "4".into(),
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
        let mut mismatched = self::event();
        mismatched.operation = "fixture.post.v1".into();
        assert!(EffectPin::for_communication_reply(
            &node,
            &json!({"chat_id":101,"text":"Received."}),
            &mismatched
        )
        .is_none());
        let args = json!({"chat_id":101,"text":"Received."});
        assert!(EffectPin::for_communication_reply(&node, &args, &event).is_some());
        assert!(EffectPin::for_communication_reply(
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
            assert!(EffectPin::for_communication_reply(&node, &rejected, &event).is_none());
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
                EffectPin::for_communication_reply(&node, &args, &event).is_none(),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_pinned_effect_consumes_the_event_once() {
        use crate::db::{self, CommunicationReplyDelivery, Urgency};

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
        let delivery = CommunicationReplyDelivery {
            credential_digest: Sha256::digest(CIPHERTEXT).into(),
            destination: "101".into(),
            operation: crate::tools::mcp_catalog::communication::PRIMARY_OPERATION.into(),
            update_id: "4".into(),
            sent_at: chrono::Utc::now().timestamp(),
            text: "Please confirm receipt.".into(),
            previous_cursor: "4".into(),
            next_cursor: "5".into(),
        };
        let message = db::enqueue_communication_reply_message(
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
        let event = db::communication_reply_event(&pool, &message.id)
            .await
            .unwrap()
            .unwrap();
        let args = json!({"chat_id": 101, "text": "Received."});
        let pin = EffectPin::for_communication_reply(&node, &args, &event).unwrap();
        let body = args.to_string();
        assert!(
            !pin.authorize_request(
                &pool,
                &node,
                RESOLVED,
                r#"{"chat_id":102,"text":"Received."}"#,
                true
            )
            .await
        );
        assert!(
            !pin.authorize_request(
                &pool,
                &node,
                "https://elsewhere.example.invalid/",
                &body,
                true
            )
            .await
        );
        assert!(
            pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
        assert!(
            !pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
    }

    #[tokio::test]
    async fn connector_consent_requires_attachment_current_credential_and_live_revision() {
        use crate::db;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, "attached", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let (node, credential) = communication_grants::fixture(&pool, &agent.id, "the_send").await;
        let args = json!({"chat_id":-100101,"text":"Received."});
        let scope = || EffectPin::for_communication_connector(&pool, &agent.id, &node, &args);
        assert!(scope().await.unwrap().is_none());
        communication_grants::put(&pool, &node.id).await.unwrap();
        assert!(communication_grants::get(&pool, &node.id).await.unwrap());
        let pin = scope().await.unwrap().unwrap();
        assert!(
            EffectPin::for_communication_connector(&pool, "not-attached", &node, &args)
                .await
                .unwrap()
                .is_none()
        );
        let mut other = node.clone();
        other.config["url"] = json!("https://api.telegram.org/bot{{$credential}}/deleteMessage");
        assert!(
            EffectPin::for_communication_connector(&pool, &agent.id, &other, &args)
                .await
                .unwrap()
                .is_none()
        );
        let body = args.to_string();
        assert!(
            pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
        communication_grants::delete(&pool, &node.id).await.unwrap();
        communication_grants::put(&pool, &node.id).await.unwrap();
        assert!(
            !pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
        let mut changed = node.config.clone();
        changed["tool_description"] = json!("Edited description");
        for (from, to) in [(&node.config, &changed), (&changed, &node.config)] {
            super::super::artifact::guarded_update(
                &pool,
                &node.id,
                &agent.id,
                from,
                None,
                Some(&to.to_string()),
            )
            .await
            .unwrap();
            assert!(!communication_grants::get(&pool, &node.id).await.unwrap());
        }
        assert!(scope().await.unwrap().is_none());
        communication_grants::put(&pool, &node.id).await.unwrap();
        let pin = scope().await.unwrap().unwrap();
        sqlx::query("UPDATE credentials SET encrypted_value = ? WHERE id = ?")
            .bind(b"fictional-rotated-generation".as_slice())
            .bind(credential)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!pin.matches_credential(b"fictional-rotated-generation"));
        assert!(!communication_grants::get(&pool, &node.id).await.unwrap());
        assert!(scope().await.unwrap().is_none());
        communication_grants::put(&pool, &node.id).await.unwrap();
        let pin = scope().await.unwrap().unwrap();
        sqlx::query("DELETE FROM agent_integrations WHERE integration_id = ?")
            .bind(&node.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            !pin.authorize_request(&pool, &node, RESOLVED, &body, true)
                .await
        );
    }

    #[test]
    fn request_must_preserve_the_judged_effect_and_bot_generation() {
        let mut node = integration();
        let event = event();
        let pin = EffectPin::for_communication_reply(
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
