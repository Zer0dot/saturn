use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use super::attachments::is_image_mime;
use super::markers::build_markers_text;
use crate::models::{DraftsState, FileAdd, UploadStatus};
use crate::net::api;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Returns local_ids to insert markers for; duplicates reuse the existing local_id.
fn process_file_list(
    files: &web_sys::FileList,
    drafts: Signal<DraftsState>,
    aid: &str,
) -> Vec<usize> {
    let mut ids = Vec::new();
    for i in 0..files.length() {
        if let Some(file) = files.get(i) {
            if let Some(id) = process_file(file, drafts, aid) {
                ids.push(id);
            }
        }
    }
    ids
}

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

pub(super) fn get_file_input(aid: &str) -> Option<web_sys::HtmlInputElement> {
    let document = web_sys::window()?.document()?;
    document
        .get_element_by_id(&format!("file-picker-{aid}"))
        .and_then(|el| el.dyn_into().ok())
}

fn get_textarea(aid: &str) -> Option<web_sys::HtmlTextAreaElement> {
    let document = web_sys::window()?.document()?;
    document
        .get_element_by_id(&format!("textarea-{aid}"))
        .and_then(|el| el.dyn_into().ok())
}

/// Builds markers for accepted files and inserts at the cursor; shared by
/// paste, drop, and file-picker handlers.
pub(super) fn ingest_files(files: &web_sys::FileList, drafts: Signal<DraftsState>, aid: &str) {
    let ids = process_file_list(files, drafts, aid);
    if !ids.is_empty() {
        let markers = build_markers_text(&ids);
        insert_text_at_cursor(drafts, aid, &markers);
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
    let cursor_char_offset = get_textarea(aid)
        .and_then(|ta| ta.selection_start().ok().flatten())
        .map(|p| p as usize);

    let current = drafts.read().chat_text(aid).to_string();
    let (new_text, new_cursor_chars) =
        insert_at_char_offset(&current, cursor_char_offset, text_to_insert);
    drafts.write().set_chat_text(aid, new_text);

    // Restore cursor position after Dioxus re-renders the textarea
    let ta_id = format!("textarea-{aid}");
    let new_pos = new_cursor_chars as u32;
    let cb = Closure::once(move || {
        if let Some(ta) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&ta_id))
            .and_then(|el| el.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
        {
            let _ = ta.set_selection_range(new_pos, new_pos);
            let _ = ta.focus();
        }
    });
    let _ = web_sys::window()
        .unwrap()
        .request_animation_frame(cb.as_ref().unchecked_ref());
    cb.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_at_char_offset_and_returns_new_cursor() {
        let (text, cursor) = insert_at_char_offset("hello world", Some(5), " brave");
        assert_eq!(text, "hello brave world");
        assert_eq!(cursor, 11);
    }

    #[test]
    fn none_offset_appends_at_end() {
        let (text, cursor) = insert_at_char_offset("abc", None, "[attachment:1]");
        assert_eq!(text, "abc[attachment:1]");
        assert_eq!(cursor, 17);
    }

    #[test]
    fn char_offset_is_utf8_safe_with_multibyte_prefix() {
        // "héllo" — insertion at char 2 must not split the 2-byte 'é'.
        let (text, cursor) = insert_at_char_offset("héllo", Some(2), "X");
        assert_eq!(text, "héXllo");
        assert_eq!(cursor, 3);
    }

    #[test]
    fn out_of_range_offset_clamps_to_end() {
        let (text, cursor) = insert_at_char_offset("ab", Some(99), "c");
        assert_eq!(text, "abc");
        assert_eq!(cursor, 3);
    }
}
