use std::collections::{HashMap, HashSet};

use super::attachments::PendingFile;
use crate::models::PendingAttachment;

/// Maps resolved attachment paths to bubble display metadata. `filename` is
/// the path basename — the label/URL the finalized history placeholder uses.
pub(super) fn pending_attachment_meta(
    paths: &[String],
    files: &[PendingFile],
) -> Vec<PendingAttachment> {
    paths
        .iter()
        .map(|path| {
            let mime = files
                .iter()
                .find(|f| f.uploaded_path.as_deref() == Some(path.as_str()))
                .map(|f| f.mime_type.clone())
                .unwrap_or_default();
            // Runtime inlines SVG as text, never an image part — render the
            // generic chip so the bubble doesn't flash <img> → text block.
            let mime = if mime.starts_with("image/svg+xml") {
                "text/plain".to_string()
            } else {
                mime
            };
            PendingAttachment {
                filename: path.rsplit('/').next().unwrap_or(path).to_string(),
                mime,
            }
        })
        .collect()
}

/// Builds marker text like "[attachment:1] [attachment:2]" (local_id + 1, 1-indexed).
pub(super) fn build_markers_text(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| format!("[attachment:{}]", id + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Removes every occurrence of `marker` from `text`. Returns None if not
/// found, so callers can skip an unnecessary signal write.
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

/// Parses [attachment:N] markers, builds an ordered attachments array, and
/// renumbers markers contiguously. Unreferenced files are appended at the end.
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

#[cfg(test)]
mod pending_attachment_meta_tests {
    use super::super::attachments::UploadStatus;
    use super::*;

    fn uploaded(local_id: usize, mime: &str, path: &str) -> PendingFile {
        PendingFile {
            local_id,
            name: "orig-name".into(),
            mime_type: mime.into(),
            size_bytes: 1,
            last_modified: 0.0,
            preview_url: None,
            status: UploadStatus::Done,
            uploaded_path: Some(path.into()),
        }
    }

    #[test]
    fn meta_keeps_path_order_and_takes_basename_plus_mime() {
        let files = vec![
            uploaded(0, "image/png", "data/uploads/aa.png"),
            uploaded(1, "text/plain", "data/uploads/bb.txt"),
        ];
        // Reversed vs files: order must follow paths (= marker numbering).
        let paths = vec![
            "data/uploads/bb.txt".to_string(),
            "data/uploads/aa.png".to_string(),
        ];
        let meta = pending_attachment_meta(&paths, &files);
        assert_eq!(
            meta,
            vec![
                PendingAttachment {
                    filename: "bb.txt".into(),
                    mime: "text/plain".into()
                },
                PendingAttachment {
                    filename: "aa.png".into(),
                    mime: "image/png".into()
                },
            ]
        );
    }

    #[test]
    fn meta_for_unknown_path_gets_empty_mime_not_a_skip() {
        let meta = pending_attachment_meta(&["data/uploads/gone.png".to_string()], &[]);
        assert_eq!(
            meta,
            vec![PendingAttachment {
                filename: "gone.png".into(),
                mime: String::new()
            }]
        );
    }

    #[test]
    fn meta_clamps_svg_to_generic_chip_mime() {
        let files = vec![
            uploaded(0, "image/svg+xml", "data/uploads/pic.svg"),
            uploaded(1, "image/svg+xml;charset=utf-8", "data/uploads/qq.svg"),
        ];
        let meta = pending_attachment_meta(
            &[
                "data/uploads/pic.svg".to_string(),
                "data/uploads/qq.svg".to_string(),
            ],
            &files,
        );
        assert_eq!(meta[0].mime, "text/plain");
        assert_eq!(meta[1].mime, "text/plain");
    }

    #[test]
    fn resolve_renumbers_by_first_appearance_and_meta_follows() {
        let files = vec![
            uploaded(0, "image/png", "data/uploads/aa.png"),
            uploaded(1, "text/plain", "data/uploads/bb.txt"),
        ];
        let (payload, attachments) = resolve_markers("[attachment:2] then [attachment:1]", &files);
        assert_eq!(payload, "[attachment:1] then [attachment:2]");
        let meta = pending_attachment_meta(&attachments, &files);
        assert_eq!(meta[0].filename, "bb.txt");
        assert_eq!(meta[1].filename, "aa.png");
    }

    #[test]
    fn resolve_dedups_repeated_markers_to_one_attachment() {
        let files = vec![uploaded(0, "image/png", "data/uploads/aa.png")];
        let (payload, attachments) = resolve_markers("[attachment:1] and [attachment:1]", &files);
        assert_eq!(payload, "[attachment:1] and [attachment:1]");
        assert_eq!(attachments, vec!["data/uploads/aa.png".to_string()]);
    }

    #[test]
    fn resolve_appends_unreferenced_files_with_contiguous_indices() {
        let files = vec![
            uploaded(0, "image/png", "data/uploads/aa.png"),
            uploaded(1, "text/plain", "data/uploads/bb.txt"),
        ];
        let (payload, attachments) = resolve_markers("no markers here", &files);
        assert_eq!(payload, "no markers here\n[attachment:1]\n[attachment:2]");
        assert_eq!(attachments.len(), 2);
    }
}
