use dioxus::prelude::*;

use crate::helpers::format::format_file_size;

#[derive(Clone, PartialEq)]
pub(super) struct PendingFile {
    pub(super) local_id: usize,
    pub(super) name: String,
    pub(super) mime_type: String,
    pub(super) size_bytes: u64,
    pub(super) preview_url: Option<String>,
    pub(super) status: UploadStatus,
    pub(super) uploaded_path: Option<String>,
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
