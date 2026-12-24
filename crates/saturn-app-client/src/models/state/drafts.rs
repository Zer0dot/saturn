//! Per-agent composer drafts (chat + ask), app-lifetime so text, attachments,
//! priority, and composer height survive panel unmounts and agent switches.

use std::collections::{BTreeSet, HashMap};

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
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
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
        self.next_chat_revision = self.next_chat_revision.wrapping_add(1);
        draft.revision = self.next_chat_revision;
        draft
    }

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
        self.bump_existing_chat(id);
        true
    }

    pub fn remove_file(&mut self, id: &str, local_id: usize) -> Option<PendingFile> {
        let draft = self.chat.get_mut(id)?;
        let idx = draft.files.iter().position(|f| f.local_id == local_id)?;
        let file = draft.files.remove(idx);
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

    /// Agents with unsent text or files.
    pub fn unsent(&self) -> BTreeSet<&str> {
        let chat = self.chat.iter();
        let chat = chat.filter(|(_, draft)| !draft.text.is_empty() || !draft.files.is_empty());
        let ask = self.ask.iter().filter(|(_, text)| !text.is_empty());
        let ids = chat.map(|(id, _)| id).chain(ask.map(|(id, _)| id));
        ids.map(String::as_str).collect()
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
            chat,
            ask,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(drafts: &mut DraftsState, id: &str, name: &str, n: u64) -> FileAdd {
        drafts.add_file(id, name.into(), "image/png".into(), n, n as f64, None)
    }

    fn upload(drafts: &mut DraftsState, id: &str, local_id: usize, name: &str, n: u64) -> bool {
        let path = Some(format!("/up/{name}"));
        drafts.set_upload_result(id, local_id, name, n, n as f64, UploadStatus::Done, path)
    }

    #[test]
    fn text_drafts_are_per_agent_and_per_composer() {
        let mut drafts = DraftsState::default();
        assert_eq!((drafts.chat_text("a"), drafts.ask_text("a")), ("", ""));
        drafts.set_chat_text("a", "draft for a".into());
        drafts.set_chat_text("b", "draft for b".into());
        drafts.set_chat_text("b", "edited b".into());
        drafts.set_ask_text("a", "ask".into());
        drafts.clear_ask("a");
        assert_eq!(drafts.chat_text("a"), "draft for a");
        assert_eq!(drafts.chat_text("b"), "edited b");
        assert_eq!(drafts.ask_text("a"), "");
    }

    #[test]
    fn add_file_ids_are_per_agent_and_dedup_needs_name_size_and_mtime() {
        let mut drafts = DraftsState::default();
        assert_eq!(add(&mut drafts, "a", "x.png", 1), FileAdd::Added(0));
        assert_eq!(add(&mut drafts, "a", "y.png", 2), FileAdd::Added(1));
        assert_eq!(add(&mut drafts, "b", "z.png", 3), FileAdd::Added(0));
        assert_eq!(add(&mut drafts, "a", "x.png", 1), FileAdd::Existing(0));
        // An in-place edit (new mtime) re-uploads instead of reusing the path.
        let edited = drafts.add_file("a", "x.png".into(), "image/png".into(), 1, 9.0, None);
        assert_eq!(edited, FileAdd::Added(2));
        let resized = drafts.add_file("a", "x.png".into(), "image/png".into(), 2, 1.0, None);
        assert_eq!(resized, FileAdd::Added(3));
        assert_eq!(add(&mut drafts, "a", "w.png", 1), FileAdd::Added(4));
    }

    #[test]
    fn upload_results_match_file_identity_and_follow_rekey() {
        let mut drafts = DraftsState::default();
        assert!(!upload(&mut drafts, "a", 0, "x.png", 1), "no draft");
        add(&mut drafts, "a", "x.png", 1);
        assert!(!upload(&mut drafts, "a", 99, "x.png", 1), "no file");
        assert!(upload(&mut drafts, "a", 0, "x.png", 1));
        let file = &drafts.chat["a"].files[0];
        assert_eq!(file.status, UploadStatus::Done);
        assert_eq!(file.uploaded_path.as_deref(), Some("/up/x.png"));

        // A removed file's stale future must not mislabel an id-reusing file.
        drafts.remove_file("a", 0);
        add(&mut drafts, "a", "b.png", 2);
        assert!(!upload(&mut drafts, "a", 0, "x.png", 1));
        assert_eq!(drafts.chat["a"].files[0].uploaded_path, None);
        assert!(upload(&mut drafts, "a", 0, "b.png", 2));

        add(&mut drafts, "local-1", "x.png", 1);
        drafts.rekey_node("local-1", "uuid-1");
        assert!(upload(&mut drafts, "uuid-1", 0, "x.png", 1));
    }

    #[cfg(feature = "ui-production")]
    #[test]
    fn pasted_image_retry_keeps_the_original_upload_identity() {
        let mut drafts = DraftsState::default();
        add(&mut drafts, "a", "image.png", 12);
        for status in [UploadStatus::Error("retry".into()), UploadStatus::Done] {
            let file = drafts.start_upload("a", 0).unwrap();
            assert_eq!(file.status, UploadStatus::Uploading);
            assert!(drafts.set_upload_result(
                "a",
                0,
                &file.name,
                file.size_bytes,
                file.last_modified,
                status,
                None,
            ));
        }
        assert_eq!(drafts.chat["a"].files[0].status, UploadStatus::Done);
    }

    #[test]
    fn remove_and_clear_return_files_and_keep_sticky_priority() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "keep me".into());
        add(&mut drafts, "a", "x.png", 1);
        let removed = drafts.remove_file("a", 0);
        assert_eq!(removed.map(|f| f.name).as_deref(), Some("x.png"));
        assert!(drafts.chat["a"].files.is_empty());
        assert!(drafts.remove_file("a", 0).is_none());

        add(&mut drafts, "a", "x.png", 1);
        drafts.chat_mut("a").is_priority = false;
        drafts.chat_mut("a").manual_height = Some(120.0);
        assert_eq!(drafts.clear_chat("a").len(), 1);
        let draft = &drafts.chat["a"];
        assert_eq!(draft.text, "");
        assert!(draft.files.is_empty());
        assert_eq!(draft.manual_height, None);
        assert!(!draft.is_priority);
        assert!(drafts.clear_chat("missing").is_empty());
        let (chat, ask) = drafts.persisted_texts();
        assert!(chat.is_empty() && ask.is_empty());

        add(&mut drafts, "a", "x.png", 1);
        drafts.set_ask_text("a", "ask".into());
        assert_eq!(drafts.remove_agent("a").len(), 1);
        assert!(!drafts.chat.contains_key("a"));
        assert!(!drafts.ask.contains_key("a"));
    }

    #[test]
    fn rekey_node_moves_chat_and_ask_entries_only_when_present() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("local-1", "typed early".into());
        drafts.set_ask_text("local-1", "ask early".into());
        drafts.rekey_node("local-1", "uuid-1");
        drafts.rekey_node("local-9", "uuid-9");
        assert_eq!(drafts.chat_text("uuid-1"), "typed early");
        assert_eq!(drafts.ask_text("uuid-1"), "ask early");
        let mut chat_keys: Vec<&String> = drafts.chat.keys().collect();
        chat_keys.extend(drafts.ask.keys());
        assert_eq!(chat_keys, ["uuid-1", "uuid-1"]);
    }

    #[test]
    fn default_entries_are_pruned_not_accumulated() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "temp".into());
        drafts.set_chat_text("a", String::new());
        drafts.set_chat_text("b", "sent".into());
        drafts.clear_chat("b");
        add(&mut drafts, "d", "x.png", 1);
        drafts.remove_file("d", 0);
        // Non-default session fields keep the entry alive through text erase.
        drafts.set_chat_text("c", "temp".into());
        drafts.chat_mut("c").is_priority = false;
        drafts.set_chat_text("c", String::new());
        drafts.set_chat_text("e", "temp".into());
        drafts.chat_mut("e").manual_height = Some(120.0);
        drafts.set_chat_text("e", String::new());
        let mut kept: Vec<&String> = drafts.chat.keys().collect();
        kept.sort();
        assert_eq!(kept, ["c", "e"]);
    }

    #[test]
    fn persisted_texts_round_trip_skips_empties_and_non_text() {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("a", "chat a".into());
        drafts.set_chat_text("empty", String::new());
        add(&mut drafts, "a", "x.png", 1);
        drafts.chat_mut("a").is_priority = false;
        drafts.set_ask_text("b", "ask b".into());
        drafts.set_ask_text("empty", String::new());

        let (chat, ask) = drafts.persisted_texts();
        let restored = DraftsState::from_texts(chat, ask);
        assert_eq!(restored.chat_text("a"), "chat a");
        assert_eq!(restored.ask_text("b"), "ask b");
        assert!(!restored.chat.contains_key("empty"));
        assert!(!restored.ask.contains_key("empty"));
        let a = &restored.chat["a"];
        assert!(a.files.is_empty());
        assert!(a.is_priority);
        assert_eq!(a.manual_height, None);
    }
}
