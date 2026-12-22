use std::collections::HashMap;

use crate::models::{PendingAttachment, PendingFile};

/// Maps resolved attachment paths to bubble display metadata. `filename` is
/// the path basename — the label/URL the finalized history placeholder uses.
pub(crate) fn pending_attachment_meta(
    paths: &[String],
    files: &[PendingFile],
) -> Vec<PendingAttachment> {
    paths
        .iter()
        .map(|path| {
            let mime = files
                .iter()
                .find(|f| f.uploaded_path.as_deref() == Some(path.as_str()))
                .map_or("", |f| f.mime_type.as_str());
            // Runtime inlines SVG as text, never an image part — render the
            // generic chip so the bubble doesn't flash <img> → text block.
            let mime = if mime.starts_with("image/svg+xml") {
                "text/plain"
            } else {
                mime
            };
            PendingAttachment {
                filename: path.rsplit('/').next().unwrap_or(path).to_string(),
                mime: mime.to_string(),
            }
        })
        .collect()
}

/// Builds marker text like "[attachment:1] [attachment:2]" (local_id + 1, 1-indexed).
pub(crate) fn build_markers_text(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| format!("[attachment:{}]", id + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Removes every occurrence of `marker` from `text`. Returns None if not
/// found, so callers can skip an unnecessary signal write.
pub(crate) fn strip_marker(text: &str, marker: &str) -> Option<String> {
    text.contains(marker).then(|| text.replace(marker, ""))
}

/// Parses [attachment:N] markers, builds an ordered attachments array, and
/// renumbers markers contiguously. Unreferenced files are appended at the end.
pub(crate) fn resolve_markers(text: &str, files: &[PendingFile]) -> (String, Vec<String>) {
    let file_paths: HashMap<usize, &str> = files
        .iter()
        .filter_map(|f| f.uploaded_path.as_deref().map(|p| (f.local_id, p)))
        .collect();

    let mut attachments: Vec<String> = Vec::new();
    let mut id_to_new_idx: HashMap<usize, usize> = HashMap::new();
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
                        result.push_str(&format!("[attachment:{new_idx}]"));
                    }
                    // else: file removed or upload pending — drop the marker
                }
            } else {
                result.push_str(&remaining[start..start + 12 + end + 1]);
            }
            remaining = &after[end + 1..];
        } else {
            result.push_str(&remaining[start..]);
            remaining = "";
            break;
        }
    }
    result.push_str(remaining);

    for file in files {
        if let Some(ref path) = file.uploaded_path {
            if !id_to_new_idx.contains_key(&file.local_id) {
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
    use super::*;
    use crate::models::UploadStatus;

    const AA: &str = "data/uploads/aa.png";
    const BB: &str = "data/uploads/bb.txt";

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
    fn meta_follows_path_order_with_basename_and_chip_mime() {
        let files = [
            uploaded(0, "image/png", AA),
            uploaded(1, "text/plain", BB),
            uploaded(2, "image/svg+xml", "data/uploads/pic.svg"),
            uploaded(3, "image/svg+xml;charset=utf-8", "data/uploads/qq.svg"),
        ];
        // Order follows paths (= marker numbering), not files; an unknown path
        // keeps its row with an empty mime; SVG renders as the generic chip.
        let paths = [
            BB,
            AA,
            "data/uploads/gone.png",
            "data/uploads/pic.svg",
            "data/uploads/qq.svg",
        ]
        .map(String::from);
        let expected = [
            ("bb.txt", "text/plain"),
            ("aa.png", "image/png"),
            ("gone.png", ""),
            ("pic.svg", "text/plain"),
            ("qq.svg", "text/plain"),
        ]
        .map(|(filename, mime)| PendingAttachment {
            filename: filename.into(),
            mime: mime.into(),
        });
        assert_eq!(pending_attachment_meta(&paths, &files), expected);
    }

    #[test]
    fn resolve_renumbers_dedups_and_appends_unreferenced_files() {
        let files = [uploaded(0, "image/png", AA), uploaded(1, "text/plain", BB)];
        for (files, text, payload, attachments) in [
            (
                &files[..],
                "[attachment:2] then [attachment:1]",
                "[attachment:1] then [attachment:2]",
                &[BB, AA][..],
            ),
            (
                &files[..1],
                "[attachment:1] and [attachment:1]",
                "[attachment:1] and [attachment:1]",
                &[AA][..],
            ),
            (
                &files[..],
                "no markers here",
                "no markers here\n[attachment:1]\n[attachment:2]",
                &[AA, BB][..],
            ),
        ] {
            let (got, paths) = resolve_markers(text, files);
            assert_eq!(got, payload, "{text}");
            assert_eq!(paths, attachments, "{text}");
        }
    }

    #[test]
    fn strip_marker_removes_every_occurrence() {
        let m = "[attachment:1]";
        for (text, expected) in [
            ("no marker", None),
            ("a [attachment:1] b", Some("a  b")),
            ("[attachment:1]x[attachment:1]", Some("x")),
            (
                "[attachment:1][attachment:1][attachment:2]",
                Some("[attachment:2]"),
            ),
            ("[attachment:12]", None),
        ] {
            assert_eq!(strip_marker(text, m).as_deref(), expected, "{text}");
        }
    }
}
