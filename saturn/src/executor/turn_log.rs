//! The turn owner's only way to add to a conversation: a row enters the
//! database and, while the turn goes on, the live transcript with it.
use super::utilities::truncation_notice;
use super::ExecutorContext;
use crate::db::{self, RowMeta};
use crate::prefix::media;
use genai::chat::ChatMessage;
use tracing::warn;

pub(super) struct Row<'a> {
    pub(super) message: ChatMessage,
    pub(super) meta: RowMeta<'a>,
    /// Sent by this turn's requests in place of the stored message.
    pub(super) live: Option<Vec<ChatMessage>>,
    /// Emits no history event.
    pub(super) quiet: bool,
}

impl<'a> Row<'a> {
    pub(super) fn new(message: ChatMessage, from_label: &'a str) -> Self {
        Self {
            message,
            meta: RowMeta {
                from_label: Some(from_label),
                ..Default::default()
            },
            live: None,
            quiet: false,
        }
    }

    /// Labeled `system` so a fork never answers with it.
    pub(super) fn truncation_notice() -> Self {
        Self::new(truncation_notice(), "system")
    }
}

impl ExecutorContext {
    /// Stores `row`, then appends it to `transcript`; a failed write leaves
    /// both unchanged.
    pub(super) async fn commit_row(
        &self,
        agent_id: &str,
        transcript: &mut impl Extend<ChatMessage>,
        row: Row<'_>,
    ) -> Result<(), sqlx::Error> {
        transcript.extend(self.store_row(agent_id, row).await?);
        Ok(())
    }

    /// Stores `row` and returns what later requests of this turn send for it.
    /// Alone, only for a row that ends the turn.
    pub(super) async fn store_row(
        &self,
        agent_id: &str,
        row: Row<'_>,
    ) -> Result<Vec<ChatMessage>, sqlx::Error> {
        let Row {
            mut message,
            meta,
            live,
            quiet,
        } = row;
        let blobs = media::detach(&mut message);
        let label = meta.from_label.unwrap_or_default();
        let stored = db::append_history_row(&self.pool, agent_id, &message, &blobs, meta).await?;
        if !quiet {
            self.events.emit_history(agent_id, &message, label, &stored);
        }
        Ok(live.unwrap_or_else(|| vec![message]))
    }

    /// Appends the notices other tasks queued. Call it only before a batch or
    /// after a tool round; a failure leaves them queued for the next call.
    pub(super) async fn commit_queued_notices(
        &self,
        agent_id: &str,
        transcript: &mut impl Extend<ChatMessage>,
    ) {
        let notices = match db::append_queued_notices(&self.pool, agent_id).await {
            Ok(notices) => notices,
            Err(error) => return warn!(agent_id, %error, "Queued notices not delivered yet"),
        };
        for (message, row) in notices {
            self.events.emit_history(agent_id, &message, "system", &row);
            transcript.extend([message]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::Transcript;
    use crate::test_support;
    use genai::chat::{ContentPart, MessageContent};
    use serde_json::to_value;

    fn image() -> ChatMessage {
        let part = ContentPart::from_binary_base64("image/png", "aGVsbG8=", Some("a.png".into()));
        ChatMessage::user(MessageContent::from_parts(vec![part]))
    }

    #[tokio::test]
    async fn a_row_is_stored_emitted_and_sent_together() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let executor = ExecutorContext::for_tests(pool.clone(), Default::default());
        let tap = test_support::tap(&executor.events, &id).await;
        let mut transcript = Transcript::new(vec![ChatMessage::system("standing")]).await;

        let row = Row::new(ChatMessage::assistant("answer"), "self");
        executor
            .commit_row(&id, &mut transcript, row)
            .await
            .unwrap();
        let mut row = Row::new(ChatMessage::user("[File: a.png]"), "self");
        row.live = Some(vec![image(), ChatMessage::user("more")]);
        row.quiet = true;
        executor
            .commit_row(&id, &mut transcript, row)
            .await
            .unwrap();
        let row = Row::new(image(), "self");
        executor
            .commit_row(&id, &mut transcript, row)
            .await
            .unwrap();

        let stored = db::get_history_messages(&pool, &id).await.unwrap();
        assert_eq!(stored.len(), 3);
        assert_eq!(transcript.len(), 5);
        for (row, sent) in [(0, 1), (2, 4)] {
            let (row, sent) = (&stored[row], &transcript[sent]);
            assert_eq!(to_value(row).unwrap(), to_value(sent).unwrap());
        }
        assert_eq!(
            to_value(&transcript[2]).unwrap(),
            to_value(image()).unwrap()
        );
        let mut blobs = media::Blobs::default();
        let unread = blobs.unread(&stored);
        blobs.merge(media::Blobs::read(&pool, &unread).await.unwrap());
        let wire = crate::prefix::Wire {
            provider: None,
            model: "claude-opus-4-8",
        };
        let sent = crate::prefix::project(&stored[2..], wire, &blobs);
        assert_eq!(sent[0].content.binaries().len(), 1);
        assert_eq!(
            test_support::queued(&tap).len(),
            2,
            "the quiet row is silent"
        );
    }

    #[tokio::test]
    async fn a_failed_write_leaves_the_transcript_and_the_blobs_unchanged() {
        let pool = test_support::pool().await;
        let id = test_support::agent(&pool, "a").await.id;
        let executor = ExecutorContext::for_tests(pool.clone(), Default::default());
        sqlx::raw_sql(
            "CREATE TRIGGER fail BEFORE INSERT ON agent_history
             BEGIN SELECT RAISE(ABORT, 'fixture'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut transcript = Vec::new();
        let row = Row::new(image(), "self");
        let failed = executor.commit_row(&id, &mut transcript, row).await;
        assert!(failed.is_err() && transcript.is_empty());
        let blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_blobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(blobs, 0);

        db::transition_agent_status(
            &pool,
            &id,
            db::AgentStatus::Idle,
            db::AgentStatus::Executing,
        )
        .await
        .unwrap();
        db::post_notice(&pool, &id, crate::prefix::NoticeKind::Pin, "pinned")
            .await
            .unwrap();
        executor.commit_queued_notices(&id, &mut transcript).await;
        assert!(transcript.is_empty(), "a notice that failed to store");
        sqlx::raw_sql("DROP TRIGGER fail")
            .execute(&pool)
            .await
            .unwrap();
        executor.commit_queued_notices(&id, &mut transcript).await;
        assert_eq!(transcript.len(), 1, "it stayed queued");
    }
}
