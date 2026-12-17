//! Per-agent composer drafts (chat + ask), app-lifetime so text, attachments,
//! priority, and composer height survive panel unmounts and agent switches.

use std::collections::HashMap;

#[derive(Clone, PartialEq)]
pub struct PendingFile {
    pub local_id: usize,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
    /// Browser `File.lastModified` (ms epoch); dedup-key part so an in-place
    /// edit re-uploads instead of serving the stale cached path.
    pub last_modified: f64,
    pub preview_url: Option<String>,
    pub status: UploadStatus,
    pub uploaded_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UploadStatus {
    Uploading,
    Done,
    Error(String),
}

/// True iff name+size+last_modified all match; a differing last_modified
/// means an in-place edit, which must re-upload rather than reuse the path.
fn is_duplicate_file(
    existing: &PendingFile,
    name: &str,
    size_bytes: u64,
    last_modified: f64,
) -> bool {
    existing.name == name
        && existing.size_bytes == size_bytes
        && existing.last_modified == last_modified
}

/// One agent's chat-composer draft.
#[derive(Clone, PartialEq)]
pub struct ChatDraft {
    #[cfg(feature = "ui-production")]
    pub revision: u64,
    pub text: String,
    pub files: Vec<PendingFile>,
    pub next_file_id: usize,
    pub is_priority: bool,
    /// Drag-resized textarea height; `None` = auto-grow.
    pub manual_height: Option<f64>,
}

impl Default for ChatDraft {
    fn default() -> Self {
        Self {
            #[cfg(feature = "ui-production")]
            revision: 0,
            text: String::new(),
            files: Vec::new(),
            next_file_id: 0,
            is_priority: true,
            manual_height: None,
        }
    }
}

/// Outcome of [`DraftsState::add_file`].
#[derive(Debug, PartialEq)]
pub enum FileAdd {
    /// Duplicate of a pending file — reuse its marker id, skip the upload.
    Existing(usize),
    /// New file appended with status `Uploading`.
    Added(usize),
}

/// All composer drafts keyed by agent id. Object-URL revocation is the
/// caller's job — methods return removed files so state stays web_sys-free.
#[derive(Clone, PartialEq, Default)]
pub struct DraftsState {
    #[cfg(feature = "ui-production")]
    next_chat_revision: u64,
    pub chat: HashMap<String, ChatDraft>,
    pub ask: HashMap<String, String>,
}

impl DraftsState {
    pub fn chat_text(&self, id: &str) -> &str {
        self.chat.get(id).map(|d| d.text.as_str()).unwrap_or("")
    }

    pub fn set_chat_text(&mut self, id: &str, text: String) {
        self.chat_mut(id).text = text;
        self.prune_if_default(id);
    }

    /// Evicts an effectively-default entry so per-agent churn can't grow the
    /// map unbounded. `next_file_id` is ignored: with no text and no files no
    /// marker can reference it, so restarting at 0 is safe (as clear_chat does).
    fn prune_if_default(&mut self, id: &str) {
        let prunable = self.chat.get(id).is_some_and(|d| {
            d.text.is_empty() && d.files.is_empty() && d.is_priority && d.manual_height.is_none()
        });
        if prunable {
            self.chat.remove(id);
        }
    }

    pub fn chat_mut(&mut self, id: &str) -> &mut ChatDraft {
        let draft = self.chat.entry(id.to_string()).or_default();
        #[cfg(feature = "ui-production")]
        {
            self.next_chat_revision = self.next_chat_revision.wrapping_add(1);
            draft.revision = self.next_chat_revision;
        }
        draft
    }

    #[cfg(feature = "ui-production")]
    fn bump_existing_chat(&mut self, id: &str) {
        if self.chat.contains_key(id) {
            self.chat_mut(id);
        }
    }

    pub fn ask_text(&self, id: &str) -> &str {
        self.ask.get(id).map(String::as_str).unwrap_or("")
    }

    pub fn set_ask_text(&mut self, id: &str, text: String) {
        self.ask.insert(id.to_string(), text);
    }

    /// Drops the entry outright — unlike chat, ask drafts carry no sticky
    /// session fields worth keeping.
    pub fn clear_ask(&mut self, id: &str) {
        self.ask.remove(id);
    }

    /// Dedups against pending files; on `Existing` the caller must revoke any
    /// preview URL it created for the rejected add.
    pub fn add_file(
        &mut self,
        id: &str,
        name: String,
        mime_type: String,
        size_bytes: u64,
        last_modified: f64,
        preview_url: Option<String>,
    ) -> FileAdd {
        let draft = self.chat_mut(id);
        if let Some(existing) = draft
            .files
            .iter()
            .find(|f| is_duplicate_file(f, &name, size_bytes, last_modified))
        {
            return FileAdd::Existing(existing.local_id);
        }
        let local_id = draft.next_file_id;
        draft.next_file_id += 1;
        draft.files.push(PendingFile {
            local_id,
            name,
            mime_type,
            size_bytes,
            last_modified,
            preview_url,
            status: UploadStatus::Uploading,
            uploaded_path: None,
        });
        FileAdd::Added(local_id)
    }

    // WebKit can return a new lastModified on every read of a pasted File.
    #[cfg(feature = "ui-production")]
    pub fn start_upload(&mut self, id: &str, local_id: usize) -> Option<PendingFile> {
        let file = self
            .chat
            .get_mut(id)?
            .files
            .iter_mut()
            .find(|f| f.local_id == local_id)?;
        file.status = UploadStatus::Uploading;
        let snapshot = file.clone();
        self.bump_existing_chat(id);
        Some(snapshot)
    }

    /// False when the draft or file is gone (agent removed mid-upload) — the
    /// detached upload future treats that as a silent no-op. Matches identity
    /// (name/size/mtime) besides local_id: pruning can reset the id counter,
    /// so a removed file's stale future must not mislabel an id-reusing file.
    #[allow(clippy::too_many_arguments)]
    pub fn set_upload_result(
        &mut self,
        id: &str,
        local_id: usize,
        name: &str,
        size_bytes: u64,
        last_modified: f64,
        status: UploadStatus,
        path: Option<String>,
    ) -> bool {
        let Some(draft) = self.chat.get_mut(id) else {
            return false;
        };
        let Some(file) = draft.files.iter_mut().find(|f| {
            f.local_id == local_id && is_duplicate_file(f, name, size_bytes, last_modified)
        }) else {
            return false;
        };
        file.status = status;
        file.uploaded_path = path;
        #[cfg(feature = "ui-production")]
        self.bump_existing_chat(id);
        true
    }

    pub fn remove_file(&mut self, id: &str, local_id: usize) -> Option<PendingFile> {
        let draft = self.chat.get_mut(id)?;
        let idx = draft.files.iter().position(|f| f.local_id == local_id)?;
        let file = draft.files.remove(idx);
        #[cfg(feature = "ui-production")]
        self.bump_existing_chat(id);
        self.prune_if_default(id);
        Some(file)
    }

    /// Post-send reset: clears text/files/height but keeps `is_priority`
    /// (the toggle is sticky per agent). Returns files for URL revocation.
    pub fn clear_chat(&mut self, id: &str) -> Vec<PendingFile> {
        let files = match self.chat.get_mut(id) {
            Some(draft) => {
                draft.text.clear();
                draft.manual_height = None;
                draft.next_file_id = 0;
                std::mem::take(&mut draft.files)
            }
            None => Vec::new(),
        };
        #[cfg(feature = "ui-production")]
        self.bump_existing_chat(id);
        self.prune_if_default(id);
        files
    }

    /// Full removal (agent deleted, not terminated). Returns files for URL
    /// revocation.
    pub fn remove_agent(&mut self, id: &str) -> Vec<PendingFile> {
        let files = self.chat.remove(id).map(|d| d.files).unwrap_or_default();
        self.ask.remove(id);
        files
    }

    /// Re-keys both draft maps when a `local-N` draft gets its server UUID.
    /// `new_id` is a freshly minted UUID, so the insert can't clobber an
    /// existing entry (which would leak its blob URLs).
    pub fn rekey_node(&mut self, old_id: &str, new_id: &str) {
        if let Some(draft) = self.chat.remove(old_id) {
            self.chat.insert(new_id.to_string(), draft);
        }
        if let Some(ask) = self.ask.remove(old_id) {
            self.ask.insert(new_id.to_string(), ask);
        }
    }

    /// Text-only projection for localStorage (attachments/priority/height are
    /// session-only). Empty texts are skipped.
    pub fn persisted_texts(&self) -> (HashMap<String, String>, HashMap<String, String>) {
        let chat = self
            .chat
            .iter()
            .filter(|(_, d)| !d.text.is_empty())
            .map(|(id, d)| (id.clone(), d.text.clone()))
            .collect();
        let ask = self
            .ask
            .iter()
            .filter(|(_, t)| !t.is_empty())
            .map(|(id, t)| (id.clone(), t.clone()))
            .collect();
        (chat, ask)
    }

    /// Rebuilds from persisted text maps; non-text fields take defaults.
    pub fn from_texts(chat: HashMap<String, String>, ask: HashMap<String, String>) -> Self {
        let chat = chat
            .into_iter()
            .filter(|(_, t)| !t.is_empty())
            .map(|(id, text)| {
                (
                    id,
                    ChatDraft {
                        text,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let ask = ask.into_iter().filter(|(_, t)| !t.is_empty()).collect();
        Self {
            #[cfg(feature = "ui-production")]
            next_chat_revision: 0,
            chat,
            ask,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(name: &str, size_bytes: u64, last_modified: f64) -> PendingFile {
        PendingFile {
            local_id: 0,
            name: name.into(),
            mime_type: "text/plain".into(),
            size_bytes,
            last_modified,
            preview_url: None,
            status: UploadStatus::Done,
            uploaded_path: Some("/uploads/x".into()),
        }
    }

    #[test]
    fn dedupes_only_when_last_modified_also_matches() {
        // Same name+size; assert the match flips solely on last_modified.
        let existing = pending("report.csv", 1024, 1_700_000_000_000.0);
        assert!(is_duplicate_file(
            &existing,
            "report.csv",
            1024,
            1_700_000_000_000.0
        ));
        assert!(!is_duplicate_file(
            &existing,
            "report.csv",
            1024,
            1_700_000_000_001.0
        ));
    }

    #[test]
    fn not_duplicate_when_name_or_size_differ() {
        let existing = pending("report.csv", 1024, 1_700_000_000_000.0);
        assert!(!is_duplicate_file(
            &existing,
            "other.csv",
            1024,
            1_700_000_000_000.0
        ));
        assert!(!is_duplicate_file(
            &existing,
            "report.csv",
            2048,
            1_700_000_000_000.0
        ));
    }

    #[test]
    fn chat_text_empty_for_unknown_agent() {
        let drafts = DraftsState::default();
        assert_eq!(drafts.chat_text("nope"), "");
        assert_eq!(drafts.ask_text("nope"), "");
    }

    #[test]
    fn chat_drafts_keyed_per_agent_are_independent() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "draft for a".into());
        drafts.set_chat_text("b", "draft for b".into());
        drafts.set_chat_text("b", "edited b".into());
        assert_eq!(drafts.chat_text("a"), "draft for a");
        assert_eq!(drafts.chat_text("b"), "edited b");
        assert_eq!(drafts.chat_text("c"), "");
    }

    #[test]
    fn ask_and_chat_maps_are_independent() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "chat".into());
        drafts.set_ask_text("a", "ask".into());
        drafts.clear_ask("a");
        assert_eq!(drafts.chat_text("a"), "chat");
        assert_eq!(drafts.ask_text("a"), "");
    }

    #[test]
    fn add_file_assigns_monotonic_local_ids() {
        let mut drafts = DraftsState::default();
        let a = drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        let b = drafts.add_file("a", "y.png".into(), "image/png".into(), 2, 2.0, None);
        assert_eq!(a, FileAdd::Added(0));
        assert_eq!(b, FileAdd::Added(1));
        // Ids are per-agent, not global.
        let other = drafts.add_file("b", "z.png".into(), "image/png".into(), 3, 3.0, None);
        assert_eq!(other, FileAdd::Added(0));
    }

    #[test]
    fn add_file_dedups_on_name_size_and_mtime() {
        let mut drafts = DraftsState::default();
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        let dup = drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        assert_eq!(dup, FileAdd::Existing(0));
        assert_eq!(drafts.chat["a"].files.len(), 1);
    }

    #[test]
    fn add_file_readds_when_last_modified_differs() {
        let mut drafts = DraftsState::default();
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        let readd = drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 2.0, None);
        assert_eq!(readd, FileAdd::Added(1));
    }

    #[test]
    fn set_upload_result_updates_status_and_path() {
        let mut drafts = DraftsState::default();
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        assert!(drafts.set_upload_result(
            "a",
            0,
            "x.png",
            1,
            1.0,
            UploadStatus::Done,
            Some("/up/x".into())
        ));
        let file = &drafts.chat["a"].files[0];
        assert_eq!(file.status, UploadStatus::Done);
        assert_eq!(file.uploaded_path.as_deref(), Some("/up/x"));
    }

    #[test]
    fn set_upload_result_false_when_agent_or_file_missing() {
        let mut drafts = DraftsState::default();
        assert!(!drafts.set_upload_result("a", 0, "x.png", 1, 1.0, UploadStatus::Done, None));
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        assert!(!drafts.set_upload_result("a", 99, "x.png", 1, 1.0, UploadStatus::Done, None));
    }

    #[test]
    fn stale_upload_result_after_id_reuse_is_rejected() {
        let mut drafts = DraftsState::default();
        // File A uploads, is removed, entry prunes, file B reuses local_id 0.
        drafts.add_file("a", "a.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.remove_file("a", 0);
        drafts.add_file("a", "b.png".into(), "image/png".into(), 2, 2.0, None);
        // A's stale future must not mislabel B; B's own result still lands.
        assert!(!drafts.set_upload_result(
            "a",
            0,
            "a.png",
            1,
            1.0,
            UploadStatus::Done,
            Some("/up/a".into())
        ));
        assert_eq!(drafts.chat["a"].files[0].uploaded_path, None);
        assert!(drafts.set_upload_result(
            "a",
            0,
            "b.png",
            2,
            2.0,
            UploadStatus::Done,
            Some("/up/b".into())
        ));
    }

    #[cfg(feature = "ui-production")]
    #[test]
    fn pasted_image_retry_keeps_the_original_upload_identity() {
        let mut drafts = DraftsState::default();
        drafts.add_file("a", "image.png".into(), "image/png".into(), 12, 1.0, None);
        let first = drafts.start_upload("a", 0).unwrap();
        assert!(drafts.set_upload_result(
            "a",
            0,
            &first.name,
            first.size_bytes,
            first.last_modified,
            UploadStatus::Error("retry".into()),
            None,
        ));
        let retry = drafts.start_upload("a", 0).unwrap();
        assert_eq!(retry.status, UploadStatus::Uploading);
        assert!(drafts.set_upload_result(
            "a",
            0,
            &retry.name,
            retry.size_bytes,
            retry.last_modified,
            UploadStatus::Done,
            Some("/up/image.png".into()),
        ));
        assert_eq!(drafts.chat["a"].files[0].status, UploadStatus::Done);
    }

    #[test]
    fn remove_file_returns_file_and_drops_it() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "keep me".into());
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        let removed = drafts.remove_file("a", 0);
        assert_eq!(removed.map(|f| f.name), Some("x.png".to_string()));
        assert!(drafts.chat["a"].files.is_empty());
        assert!(drafts.remove_file("a", 0).is_none());
    }

    #[test]
    fn clear_chat_returns_files_and_keeps_priority() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "hello".into());
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.chat_mut("a").is_priority = false;
        drafts.chat_mut("a").manual_height = Some(120.0);
        let files = drafts.clear_chat("a");
        assert_eq!(files.len(), 1);
        let draft = &drafts.chat["a"];
        assert_eq!(draft.text, "");
        assert!(draft.files.is_empty());
        assert_eq!(draft.manual_height, None);
        assert!(!draft.is_priority);
        assert!(drafts.clear_chat("missing").is_empty());
    }

    #[test]
    fn rekey_node_moves_chat_and_ask_entries() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("local-1", "typed early".into());
        drafts.set_ask_text("local-1", "ask early".into());
        drafts.rekey_node("local-1", "uuid-1");
        assert_eq!(drafts.chat_text("uuid-1"), "typed early");
        assert_eq!(drafts.ask_text("uuid-1"), "ask early");
        assert!(!drafts.chat.contains_key("local-1"));
        assert!(!drafts.ask.contains_key("local-1"));
    }

    #[test]
    fn rekey_node_noop_when_absent_and_leaves_others() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("other", "keep".into());
        drafts.rekey_node("local-9", "uuid-9");
        assert_eq!(drafts.chat_text("other"), "keep");
        assert!(!drafts.chat.contains_key("uuid-9"));
    }

    #[test]
    fn upload_result_lands_under_new_id_after_rekey() {
        let mut drafts = DraftsState::default();
        drafts.add_file("local-1", "x.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.rekey_node("local-1", "uuid-1");
        assert!(drafts.set_upload_result(
            "uuid-1",
            0,
            "x.png",
            1,
            1.0,
            UploadStatus::Done,
            Some("/up/x".into())
        ));
    }

    #[test]
    fn remove_agent_drops_both_maps_and_returns_files() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "bye".into());
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.set_ask_text("a", "ask".into());
        let files = drafts.remove_agent("a");
        assert_eq!(files.len(), 1);
        assert!(!drafts.chat.contains_key("a"));
        assert!(!drafts.ask.contains_key("a"));
    }

    #[test]
    fn default_entries_are_pruned_not_accumulated() {
        let mut drafts = DraftsState::default();
        // Type-then-erase must not leave a live empty entry behind.
        drafts.set_chat_text("a", "temp".into());
        drafts.set_chat_text("a", String::new());
        assert!(!drafts.chat.contains_key("a"));
        // clear_chat on a default-priority draft evicts the whole entry.
        drafts.set_chat_text("b", "sent".into());
        drafts.clear_chat("b");
        assert!(!drafts.chat.contains_key("b"));
        // Non-default session fields keep the entry alive through text erase.
        drafts.set_chat_text("c", "temp".into());
        drafts.chat_mut("c").is_priority = false;
        drafts.set_chat_text("c", String::new());
        assert!(!drafts.chat["c"].is_priority);
        // Removing the last file of an otherwise-default draft evicts it.
        drafts.add_file("d", "x.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.remove_file("d", 0);
        assert!(!drafts.chat.contains_key("d"));
        // A drag-resized height alone also keeps the entry alive.
        drafts.set_chat_text("e", "temp".into());
        drafts.chat_mut("e").manual_height = Some(120.0);
        drafts.set_chat_text("e", String::new());
        assert_eq!(drafts.chat["e"].manual_height, Some(120.0));
    }

    #[test]
    fn cleared_entry_skips_persistence_but_keeps_session_fields() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "hello".into());
        drafts.chat_mut("a").is_priority = false;
        drafts.clear_chat("a");
        let (chat, ask) = drafts.persisted_texts();
        assert!(chat.is_empty() && ask.is_empty());
        // In-session re-open still sees the sticky priority.
        assert!(!drafts.chat["a"].is_priority);
    }

    #[test]
    fn persisted_texts_round_trip_skips_empties_and_non_text() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "chat a".into());
        drafts.set_chat_text("empty", String::new());
        drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 1.0, None);
        drafts.chat_mut("a").is_priority = false;
        drafts.set_ask_text("b", "ask b".into());
        drafts.set_ask_text("empty", String::new());

        let (chat, ask) = drafts.persisted_texts();
        let restored = DraftsState::from_texts(chat, ask);
        assert_eq!(restored.chat_text("a"), "chat a");
        assert_eq!(restored.ask_text("b"), "ask b");
        assert!(!restored.chat.contains_key("empty"));
        assert!(!restored.ask.contains_key("empty"));
        // Session-only fields reset to defaults on restore.
        let a = &restored.chat["a"];
        assert!(a.files.is_empty());
        assert!(a.is_priority);
        assert_eq!(a.manual_height, None);
    }
}
