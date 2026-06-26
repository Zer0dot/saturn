use dioxus::prelude::*;

use crate::helpers::format::format_file_size;

#[derive(Clone, PartialEq)]
pub(super) struct PendingFile {
    pub(super) local_id: usize,
    pub(super) name: String,
    pub(super) mime_type: String,
    pub(super) size_bytes: u64,
    /// Browser `File.lastModified` (ms epoch). Part of the dedup key so an
    /// overwritten file edited to the same size is re-uploaded, not served stale.
    pub(super) last_modified: f64,
    pub(super) preview_url: Option<String>,
    pub(super) status: UploadStatus,
    pub(super) uploaded_path: Option<String>,
}

/// Whether an already-pending file is the same one being re-added: name + size +
/// last-modified must all match. Including `last_modified` distinguishes a file
/// that was edited in place (same name and size, newer timestamp) so it re-uploads
/// instead of returning the stale cached `uploaded_path`.
pub(super) fn is_duplicate_file(
    existing: &PendingFile,
    name: &str,
    size_bytes: u64,
    last_modified: f64,
) -> bool {
    existing.name == name
        && existing.size_bytes == size_bytes
        && existing.last_modified == last_modified
}

#[derive(Clone, PartialEq)]
pub(super) enum UploadStatus {
    Uploading,
    Done,
    Error(String),
}

pub(super) fn is_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/svg+xml"
    )
}

pub(super) fn revoke_all_object_urls(files: &[PendingFile]) {
    for file in files {
        if let Some(ref url) = file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

pub(super) fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

#[component]
pub(super) fn AttachmentChip(file: PendingFile, on_remove: EventHandler<usize>) -> Element {
    let size_str = format_file_size(file.size_bytes);
    let ext = file_extension(&file.name).to_uppercase();
    let local_id = file.local_id;

    let (status_class, status_icon) = match &file.status {
        UploadStatus::Uploading => ("text-sky animate-pulse", "..."),
        UploadStatus::Done => ("text-good", "ok"),
        UploadStatus::Error(_) => ("text-hot", "err"),
    };

    rsx! {
        div {
            class: "flex items-center gap-1.5 px-2 py-1 bg-gray-800 rounded border border-gray-600 max-w-[200px]",
            if let Some(ref url) = file.preview_url {
                img {
                    src: "{url}",
                    class: "w-8 h-8 rounded object-cover flex-shrink-0",
                }
            } else {
                span {
                    class: "text-[9px] text-gray-400 font-mono bg-gray-700 px-1 py-0.5 rounded flex-shrink-0",
                    "{ext}"
                }
            }
            div {
                class: "min-w-0 flex-1",
                p {
                    class: "text-[10px] text-gray-300 truncate",
                    title: "{file.name}",
                    "{file.name}"
                }
                p {
                    class: "text-[9px] text-gray-500",
                    "{size_str}"
                }
            }
            span {
                class: "text-[9px] {status_class}",
                "{status_icon}"
            }
            button {
                class: "text-mute hover:text-hot text-xs leading-none",
                onclick: move |_| on_remove.call(local_id),
                "x"
            }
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
        // name + size identical: old name+size-only logic would dedupe regardless of
        // timestamp. Assert the match flips solely on last_modified to lock it into the key.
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
    fn reuploads_when_last_modified_differs() {
        // Overwritten file: same name and size, newer timestamp -> not a duplicate.
        let existing = pending("report.csv", 1024, 1_700_000_000_000.0);
        assert!(!is_duplicate_file(
            &existing,
            "report.csv",
            1024,
            1_700_000_005_000.0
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
}
