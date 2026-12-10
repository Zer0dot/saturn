use super::setup::BatchItem;
use crate::db::{self, Agent, MessageSender, TelegramReplyEvent};

pub(super) async fn for_batch(
    pool: &sqlx::SqlitePool,
    agent: &Agent,
    batch: &[BatchItem],
) -> Option<TelegramReplyEvent> {
    if agent.ephemeral_parent_id.is_some() || agent.is_skill_scout {
        return None;
    }
    let mut latest: Option<TelegramReplyEvent> = None;
    for item in batch {
        if item.message.sender != MessageSender::System || item.message.to_agent != agent.id {
            return None;
        }
        let event = db::telegram_reply_event(pool, &item.message.id)
            .await
            .ok()??;
        if !db::telegram_reply_is_fresh(event.sent_at, chrono::Utc::now().timestamp()) {
            return None;
        }
        if let Some(current) = &latest {
            if event.watcher_id != current.watcher_id
                || event.credential_digest != current.credential_digest
                || event.chat_id != current.chat_id
            {
                return None;
            }
        }
        if latest
            .as_ref()
            .is_none_or(|old| event.update_id > old.update_id)
        {
            latest = Some(event);
        }
    }
    latest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Message, MessageType, TelegramReplyDelivery, Urgency};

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
        let agent = db::create_agent(&pool, "receiver", None, None, None, None, None, None, false)
            .await
            .unwrap();
        let watcher = db::create_integration(
            &pool,
            "watcher",
            "watcher",
            "fixture",
            r#"{"http_poll":{"cursor":"1"}}"#,
            false,
            "self_only",
            "agent",
            &agent.id,
        )
        .await
        .unwrap();
        let mut fixtures = Vec::new();
        let now = chrono::Utc::now().timestamp();
        for (index, chat, sent_at) in [
            (1, 101, now),
            (2, 101, now),
            (3, 102, now),
            (4, 101, now - 86_400),
        ] {
            let message = db::enqueue_telegram_reply_message(
                &pool,
                &watcher.id,
                &agent.id,
                Urgency::Priority,
                "[trigger:watcher:fictional] Please reply",
                &TelegramReplyDelivery {
                    credential_digest: [7; 32],
                    chat_id: chat,
                    update_id: index,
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
            &MessageSender::System,
            &agent.id,
            MessageType::System,
            Urgency::Priority,
            None,
            "[trigger:watcher:fictional] Please reply",
            None,
            None,
        )
        .await
        .unwrap();
        fixtures.push(queued(forged));
        assert_eq!(
            for_batch(&pool, &agent, &fixtures[..2])
                .await
                .unwrap()
                .update_id,
            2
        );
        assert!(for_batch(&pool, &agent, &fixtures[1..3]).await.is_none());
        assert!(for_batch(&pool, &agent, &fixtures[3..4]).await.is_none());
        assert!(for_batch(&pool, &agent, &fixtures[4..]).await.is_none());
        assert!(
            db::consume_telegram_reply_event(&pool, &fixtures[1].message.id)
                .await
                .unwrap()
        );
        assert!(for_batch(&pool, &agent, &fixtures[..2]).await.is_none());
    }
}
