use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::attachments::is_image_mime;
use super::markers::build_markers_text;
use crate::models::{DraftsState, FileAdd, UploadStatus};
use crate::net::api;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Returns the local_id for the marker; duplicates reuse the existing file's id.
fn process_file(file: web_sys::File, mut drafts: Signal<DraftsState>, aid: &str) -> Option<usize> {
    let name = file.name();
    let mime = file.type_();
    let size = file.size() as u64;
    let last_modified = file.last_modified();

    if size > MAX_FILE_SIZE {
        web_sys::console::warn_1(
            &format!("File too large: {name} ({size} bytes, max 10MB)").into(),
        );
        return None;
    }

    let preview_url = if is_image_mime(&mime) {
        web_sys::Url::create_object_url_with_blob(&file).ok()
    } else {
        None
    };

    let upload_name = name.clone();
    let added = drafts
        .write()
        .add_file(aid, name, mime, size, last_modified, preview_url.clone());
    let id = match added {
        // Duplicate of a pending file: reuse its id, drop the fresh preview.
        FileAdd::Existing(id) => {
            if let Some(ref url) = preview_url {
                let _ = web_sys::Url::revoke_object_url(url);
            }
            return Some(id);
        }
        FileAdd::Added(id) => id,
    };

    // Detached future: the drafts store is app-lifetime, so a panel unmount
    // mid-upload can't drop the storage out from under this write.
    let agent_id = aid.to_string();
    wasm_bindgen_futures::spawn_local(async move {
        let (status, path) = match api::upload_file(&file).await {
            Ok(resp) => (UploadStatus::Done, Some(resp.path)),
            Err(e) => (UploadStatus::Error(e), None),
        };
        if let Ok(mut d) = drafts.try_write() {
            d.set_upload_result(
                &agent_id,
                id,
                &upload_name,
                size,
                last_modified,
                status,
                path,
            );
        }
    });

    Some(id)
}

/// The mounted DOM element `id` as `T`, if present and of that type.
pub(super) fn element_by_id<T: JsCast>(id: &str) -> Option<T> {
    web_sys::window()?
        .document()?
        .get_element_by_id(id)?
        .dyn_into()
        .ok()
}

/// Builds markers for accepted files and inserts at the cursor; shared by
/// paste, drop, and file-picker handlers. Duplicates reuse their local_id.
pub(super) fn ingest_files(files: &web_sys::FileList, drafts: Signal<DraftsState>, aid: &str) {
    let ids: Vec<usize> = (0..files.length())
        .filter_map(|i| files.get(i))
        .filter_map(|file| process_file(file, drafts, aid))
        .collect();
    if !ids.is_empty() {
        insert_text_at_cursor(drafts, aid, &build_markers_text(&ids));
    }
}

/// Char-offset insert; `None` or out-of-range offsets append at the end.
/// Returns the new text and the post-insert cursor position in chars.
fn insert_at_char_offset(current: &str, cursor: Option<usize>, insert: &str) -> (String, usize) {
    let char_count = current.chars().count();
    let char_off = cursor.unwrap_or(char_count).min(char_count);
    let byte_pos = current
        .char_indices()
        .nth(char_off)
        .map(|(i, _)| i)
        .unwrap_or(current.len());

    let mut new_text = current.to_string();
    new_text.insert_str(byte_pos, insert);
    (new_text, char_off + insert.chars().count())
}

/// Inserts text at the cursor (falls back to appending if position unknown).
fn insert_text_at_cursor(mut drafts: Signal<DraftsState>, aid: &str, text_to_insert: &str) {
    let ta_id = format!("textarea-{aid}");
    let cursor_char_offset = element_by_id::<web_sys::HtmlTextAreaElement>(&ta_id)
        .and_then(|ta| ta.selection_start().ok().flatten())
        .map(|p| p as usize);

    let current = drafts.read().chat_text(aid).to_string();
    let (new_text, new_cursor_chars) =
        insert_at_char_offset(&current, cursor_char_offset, text_to_insert);
    drafts.write().set_chat_text(aid, new_text);

    // Restore the cursor after Dioxus re-renders the textarea.
    let new_pos = new_cursor_chars as u32;
    crate::helpers::dom::next_frame(move || {
        if let Some(ta) = element_by_id::<web_sys::HtmlTextAreaElement>(&ta_id) {
            let _ = ta.set_selection_range(new_pos, new_pos);
            let _ = ta.focus();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_at_char_offset_returns_text_and_new_cursor() {
        let cases = [
            ("hello world", Some(5), " brave", "hello brave world", 11),
            ("abc", None, "[attachment:1]", "abc[attachment:1]", 17),
            // Insertion at char 2 must not split the 2-byte 'é'.
            ("héllo", Some(2), "X", "héXllo", 3),
            ("ab", Some(99), "c", "abc", 3),
        ];
        for (current, cursor, insert, text, new_cursor) in cases {
            assert_eq!(
                insert_at_char_offset(current, cursor, insert),
                (text.to_string(), new_cursor),
                "{current:?} @ {cursor:?}"
            );
        }
    }
}
