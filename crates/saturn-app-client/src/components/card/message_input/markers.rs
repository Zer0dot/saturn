use std::collections::{HashMap, HashSet};

use super::attachments::PendingFile;

/// Build marker text for the given file local_ids, e.g. "[attachment:1] [attachment:2]".
/// Marker numbers are local_id + 1 (1-indexed).
pub(super) fn build_markers_text(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| format!("[attachment:{}]", id + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Remove every occurrence of the given attachment marker (e.g. `[attachment:3]`) from
/// `text` in a single pass. Returns None if no occurrence was found, so callers can
/// avoid an unnecessary signal write.
pub(super) fn strip_marker(text: &str, marker: &str) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;
    let mut found = false;
    while let Some(idx) = remaining.find(marker) {
        result.push_str(&remaining[..idx]);
        remaining = &remaining[idx + marker.len()..];
        found = true;
    }
    if !found {
        return None;
    }
    result.push_str(remaining);
    Some(result)
}

/// Parse [attachment:N] markers in text (where N = local_id + 1), build an ordered
/// attachments array, and renumber markers to be contiguous 1-indexed.
/// Files not referenced by any marker are appended at the end.
pub(super) fn resolve_markers(text: &str, files: &[PendingFile]) -> (String, Vec<String>) {
    let file_paths: HashMap<usize, &str> = files
        .iter()
        .filter_map(|f| f.uploaded_path.as_deref().map(|p| (f.local_id, p)))
        .collect();

    let mut attachments: Vec<String> = Vec::new();
    let mut id_to_new_idx: HashMap<usize, usize> = HashMap::new();
    let mut referenced: HashSet<usize> = HashSet::new();
    let mut result = String::new();
    let mut remaining = text;

    while let Some(start) = remaining.find("[attachment:") {
        result.push_str(&remaining[..start]);
        let after = &remaining[start + 12..]; // skip "[attachment:"
        if let Some(end) = after.find(']') {
            if let Ok(n) = after[..end].parse::<usize>() {
                if n > 0 {
                    let local_id = n - 1;
                    if let Some(&path) = file_paths.get(&local_id) {
                        let new_idx = *id_to_new_idx.entry(local_id).or_insert_with(|| {
                            attachments.push(path.to_string());
                            attachments.len()
                        });
                        referenced.insert(local_id);
                        result.push_str(&format!("[attachment:{new_idx}]"));
                    }
                    // else: file removed or upload pending — drop the marker
                }
            } else {
                // Not a number — keep text as-is
                result.push_str(&remaining[start..start + 12 + end + 1]);
            }
            remaining = &after[end + 1..];
        } else {
            // No closing bracket — keep remainder as-is
            result.push_str(&remaining[start..]);
            remaining = "";
            break;
        }
    }
    result.push_str(remaining);

    // Append markers for files not referenced in the text
    for file in files {
        if let Some(ref path) = file.uploaded_path {
            if !referenced.contains(&file.local_id) {
                attachments.push(path.clone());
                let idx = attachments.len();
                if !result.is_empty() && !result.ends_with('\n') {
                    result.push('\n');
                }
                result.push_str(&format!("[attachment:{idx}]"));
            }
        }
    }

    (result, attachments)
}
