//! Media no answered request carried yet: a refusal may be about it.
use crate::context::Transcript;
use crate::db;
use crate::executor::message_builder::text_instead_of;
use crate::executor::{llm_retry, ExecutorContext, ExecutorError};
use crate::prefix::media;
use genai::chat::{Binary, ContentPart};
use std::collections::HashSet;
use tracing::warn;

/// Sources of the media that the turn sends as text since a refusal. Stored
/// that way once a request is answered; until then their rows keep the media.
#[derive(Default)]
pub(super) struct Withheld(HashSet<String>);

impl Withheld {
    /// Forgets them, after the transcript was loaded again.
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    fn text(&self, binary: &Binary, model: &str) -> Option<ContentPart> {
        let withheld = media::new_source(binary).is_some_and(|it| self.0.contains(it));
        withheld.then(|| text_instead_of(binary.clone(), model))
    }
}

impl ExecutorContext {
    /// Puts text in place of all new media when `error` refuses the request.
    /// `false`, with nothing changed, when that cannot help or was tried.
    pub(super) async fn withhold_new_media(
        &self,
        error: &ExecutorError,
        transcript: &mut Transcript,
        withheld: &mut Withheld,
    ) -> bool {
        let refused = matches!(error, ExecutorError::Llm(error) if llm_retry::is_refused(error));
        if !refused || !withheld.0.is_empty() {
            return false;
        }
        let media = transcript.iter().flat_map(|row| row.content.binaries());
        withheld.0 = media
            .filter_map(media::new_source)
            .map(str::to_owned)
            .collect();
        if withheld.0.is_empty() {
            return false;
        }
        let text = |binary: &Binary| withheld.text(binary, &self.model);
        transcript
            .edit(|rows| {
                for row in rows {
                    media::rewrite(row, text);
                }
            })
            .await;
        true
    }

    /// After an answer: media that its request carried stays for good, and
    /// media that it did not need is text for good.
    pub(super) async fn settle_new_media(
        &self,
        agent_id: &str,
        transcript: &mut Transcript,
        withheld: &mut Withheld,
    ) {
        let withheld = std::mem::take(withheld);
        let mut media = transcript.iter().flat_map(|row| row.content.binaries());
        let carried = media.any(|binary| media::new_source(binary).is_some());
        if !carried && withheld.0.is_empty() {
            return;
        }
        let settle = |binary: &Binary| {
            let text = withheld.text(binary, &self.model);
            text.or_else(|| media::accepted(binary).map(ContentPart::Binary))
        };
        // Unsettled rows only cost another refusal, so the turn goes on.
        if let Err(error) = db::rewrite_media(&self.pool, agent_id, settle).await {
            warn!(agent_id, %error, "New media not settled");
        }
        if carried {
            transcript.note_media(media::accepted);
        }
    }
}
