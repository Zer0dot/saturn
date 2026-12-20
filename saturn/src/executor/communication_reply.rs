use super::setup::BatchItem;
use crate::db::{self, Agent, CommunicationReplyEvent, MessageSender};

pub(super) async fn for_batch(
    pool: &sqlx::SqlitePool,
    agent: &Agent,
    batch: &[BatchItem],
) -> Option<CommunicationReplyEvent> {
    if agent.ephemeral_parent_id.is_some() || agent.is_skill_scout {
        return None;
    }
    let mut latest: Option<CommunicationReplyEvent> = None;
    for item in batch {
        if item.message.sender != MessageSender::System || item.message.to_agent != agent.id {
            return None;
        }
        let event = db::communication_reply_event(pool, &item.message.id)
            .await
            .ok()??;
        if !db::communication_reply_is_fresh(event.sent_at, chrono::Utc::now().timestamp()) {
            return None;
        }
        if let Some(current) = &latest {
            if event.watcher_id != current.watcher_id
                || event.credential_digest != current.credential_digest
                || event.operation != current.operation
                || event.destination != current.destination
            {
                return None;
            }
            if !crate::watcher::communication::newer(
                &event.operation,
                &event.update_id,
                &current.update_id,
            )? {
                continue;
            }
        }
        latest = Some(event);
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{CommunicationReplyDelivery, Message, MessageType, Urgency};

    fn queued(message: Message) -> BatchItem {
        BatchItem {
            message,
            user_parts: Vec::new(),
            from_label: "Watcher".into(),
        }
    }

    #[tokio::test]
    async fn only_unconsumed_recent_events_from_the_accepted_unambiguous_batch_are_scoped() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        db::run_migrations(&pool).await.unwrap();
        let agent = db::create_agent(&pool, db::NewAgent::new("receiver"))
            .await
            .unwrap();
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "fixture",
            r#"{"http_poll":{"cursor":"9"}}"#,
            false,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let mut fixtures = Vec::new();
        let now = chrono::Utc::now().timestamp();
        let op = crate::watcher::communication::TEST_OPERATION;
        for (index, destination, sent_at, operation) in [
            (9, "a", now, op),
            (10, "a", now, op),
            (11, "b", now, op),
            (12, "b", now, "unrelated"),
            (13, "a", now - 86_400, op),
        ] {
            let message = db::enqueue_communication_reply_message(
                &pool,
                &watcher.id,
                &agent.id,
                Urgency::Priority,
                "[trigger:watcher:fictional] Please reply",
                &CommunicationReplyDelivery {
                    credential_digest: [7; 32],
                    operation: operation.into(),
                    destination: destination.into(),
                    update_id: index.to_string(),
                    text: "Please reply".into(),
                    sent_at,
                    previous_cursor: index.to_string(),
                    next_cursor: (index + 1).to_string(),
                },
            )
            .await
            .unwrap()
            .unwrap();
            fixtures.push(queued(message));
        }
        let forged = db::create_message(
            &pool,
            db::NewMessage {
                msg_type: MessageType::System,
                urgency: Urgency::Priority,
                ..db::NewMessage::new(
                    &MessageSender::System,
                    &agent.id,
                    "[trigger:watcher:fictional] Please reply",
                )
            },
        )
        .await
        .unwrap();
        fixtures.push(queued(forged));
        assert_eq!(
            for_batch(&pool, &agent, &fixtures[..2])
                .await
                .unwrap()
                .update_id,
            "10"
        );
        assert!(for_batch(&pool, &agent, &fixtures[1..3]).await.is_none());
        assert!(for_batch(&pool, &agent, &fixtures[2..4]).await.is_none());
        assert!(for_batch(&pool, &agent, &fixtures[4..5]).await.is_none());
        assert!(for_batch(&pool, &agent, &fixtures[5..]).await.is_none());
        assert!(
            db::consume_communication_reply_event(&pool, &fixtures[1].message.id)
                .await
                .unwrap()
        );
        assert!(for_batch(&pool, &agent, &fixtures[..2]).await.is_none());
    }
}
