use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use super::attachments::{is_duplicate_file, is_image_mime, PendingFile, UploadStatus};
use super::markers::build_markers_text;
use crate::net::api;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB

/// Process a list of files, returning the local_ids of files to insert markers for.
/// Duplicates return the existing file's local_id (marker inserted, no re-upload).
fn process_file_list(
    files: &web_sys::FileList,
    pending_files: Signal<Vec<PendingFile>>,
    next_file_id: Signal<usize>,
) -> Vec<usize> {
    let mut ids = Vec::new();
    for i in 0..files.length() {
        if let Some(file) = files.get(i) {
            if let Some(id) = process_file(file, pending_files, next_file_id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Process a single file. Returns the local_id to use for the marker.
/// If the file is a duplicate of an already-pending file, returns the existing
/// file's local_id (so a new marker is inserted without re-uploading).
fn process_file(
    file: web_sys::File,
    mut pending_files: Signal<Vec<PendingFile>>,
    mut next_file_id: Signal<usize>,
) -> Option<usize> {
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

    // Duplicate of already-pending file: return existing id for marker, skip upload
    if let Some(existing) = pending_files
        .read()
        .iter()
        .find(|f| is_duplicate_file(f, &name, size, last_modified))
    {
        return Some(existing.local_id);
    }

    let id = next_file_id();
    next_file_id.set(id + 1);

    let preview_url = if is_image_mime(&mime) {
        web_sys::Url::create_object_url_with_blob(&file).ok()
    } else {
        None
    };

    pending_files.write().push(PendingFile {
        local_id: id,
        name,
        mime_type: mime,
        size_bytes: size,
        last_modified,
        preview_url,
        status: UploadStatus::Uploading,
        uploaded_path: None,
    });

    wasm_bindgen_futures::spawn_local(async move {
        let (status, path) = match api::upload_file(&file).await {
            Ok(resp) => (UploadStatus::Done, Some(resp.path)),
            Err(e) => (UploadStatus::Error(e), None),
        };
        let mut files = pending_files.write();
        if let Some(f) = files.iter_mut().find(|f| f.local_id == id) {
            f.status = status;
            f.uploaded_path = path;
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

/// Process files from a FileList and, if any are accepted, build markers and insert
/// them at the textarea cursor. Shared by paste, drop, and file-picker handlers.
pub(super) fn ingest_files(
    files: &web_sys::FileList,
    pending_files: Signal<Vec<PendingFile>>,
    next_file_id: Signal<usize>,
    input_text: Signal<String>,
    aid: &str,
) {
    let ids = process_file_list(files, pending_files, next_file_id);
    if !ids.is_empty() {
        let markers = build_markers_text(&ids);
        insert_text_at_cursor(input_text, aid, &markers);
    }
}

/// Insert text at the textarea's current cursor position, updating the input_text signal.
/// Falls back to appending at the end if cursor position is unavailable.
fn insert_text_at_cursor(mut input_text: Signal<String>, aid: &str, text_to_insert: &str) {
    let cursor_char_offset = get_textarea(aid)
        .and_then(|ta| ta.selection_start().ok().flatten())
        .map(|p| p as usize);

    let current = input_text.read().clone();
    let original_char_count = current.chars().count();

    let byte_pos = match cursor_char_offset {
        Some(char_off) => current
            .char_indices()
            .nth(char_off)
            .map(|(i, _)| i)
            .unwrap_or(current.len()),
        None => current.len(),
    };

    let mut new_text = current;
    new_text.insert_str(byte_pos, text_to_insert);

    let new_cursor_chars =
        cursor_char_offset.unwrap_or(original_char_count) + text_to_insert.chars().count();
    input_text.set(new_text);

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
