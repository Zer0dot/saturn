//! The turn owner's only way to add to a conversation: a row enters the
//! database and, while the turn goes on, the live transcript with it.
use super::utilities::{truncation_notice, CONTINUE_PROMPT, FILTERED_TURN_NOTICE};
use super::{ExecutorContext, ExecutorError};
use crate::context::ingress;
use crate::db::{self, RowMeta};
use crate::history_projection::seen;
use crate::prefix::{media, Notice, NoticeKind};
use genai::chat::{ChatMessage, ChatRole};
use serde_json::json;
use tracing::warn;

pub(super) struct Row<'a> {
    pub(super) message: ChatMessage,
    pub(super) meta: RowMeta<'a>,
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
            quiet: false,
        }
    }

    /// Says what cut a reply off: the output limit when `truncated`, else a
    /// content filter. Labeled `system` so a fork never answers with it.
    pub(super) fn cut_notice(truncated: bool) -> Self {
        let notice = if truncated {
            truncation_notice()
        } else {
            ChatMessage::user(FILTERED_TURN_NOTICE)
        };
        Self::new(notice, "system")
    }

    /// Asks for the reply that a turn on the queued messages `ids` still owes.
    pub(super) fn continue_notice(ids: Vec<String>) -> Self {
        let mut row = Self::new(ChatMessage::system(CONTINUE_PROMPT), "system");
        row.meta.notice = Some(Notice {
            kind: NoticeKind::Continue,
            value: ids.into(),
        });
        row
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
    ) -> Result<(), ExecutorError> {
        transcript.extend([self.store_row(agent_id, row).await?]);
        Ok(())
    }

    /// Stores `row` and returns the message in it, its oversized parts cut for
    /// good. Alone, only for a row that ends the turn.
    pub(super) async fn store_row(
        &self,
        agent_id: &str,
        mut row: Row<'_>,
    ) -> Result<ChatMessage, ExecutorError> {
        let blobs = media::detach(&mut row.message);
        self.cut_oversized(agent_id, &mut row).await?;
        let Row {
            message,
            meta,
            quiet,
        } = row;
        let label = meta.from_label.unwrap_or_default();
        let stored = db::append_history_row(&self.pool, agent_id, &message, &blobs, meta).await?;
        if !quiet {
            self.events.emit_history(agent_id, &message, label, &stored);
        }
        Ok(message)
    }

    /// Cuts what is too long for the window, wherever `row` will be sent; its
    /// readers still see all of it.
    pub(super) async fn cut_oversized(
        &self,
        agent_id: &str,
        row: &mut Row<'_>,
    ) -> Result<(), ExecutorError> {
        let window = self.context_config.max_tokens;
        let message = &mut row.message;
        if ingress::is_oversized(message, window) {
            let whole = seen(&json!(message));
            // The asker of a fork gets its answer from the stored rows.
            let answers = message.role == ChatRole::Assistant
                && db::get_agent(&self.pool, agent_id)
                    .await?
                    .is_some_and(|agent| agent.ephemeral_parent_id.is_some());
            if ingress::bound_parts(message, window, Some(self.archive()), answers)? {
                row.meta.shown = Some(whole);
            }
        }
        Ok(())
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
        let mut row = Row::new(ChatMessage::user("quiet"), "self");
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
        assert_eq!(
            to_value(&stored).unwrap(),
            to_value(&transcript[1..]).unwrap()
        );
        let mut blobs = media::Blobs::default();
        let unread = blobs.unread(&stored);
        blobs.merge(media::Blobs::read(&pool, &unread).await.unwrap());
        let wire = crate::prefix::Wire {
            provider: None,
            model: "claude-opus-4-8",
            binding: None,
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
