use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::format::format_file_size;
use crate::net::api;

const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB

#[derive(Clone, PartialEq)]
struct PendingFile {
    local_id: usize,
    name: String,
    mime_type: String,
    size_bytes: u64,
    preview_url: Option<String>,
    status: UploadStatus,
    uploaded_path: Option<String>,
}

#[derive(Clone, PartialEq)]
enum UploadStatus {
    Uploading,
    Done,
    Error(String),
}

fn is_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/svg+xml"
    )
}

fn revoke_all_object_urls(files: &[PendingFile]) {
    for file in files {
        if let Some(ref url) = file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

fn process_file(
    file: web_sys::File,
    mut pending_files: Signal<Vec<PendingFile>>,
    mut next_file_id: Signal<usize>,
) {
    let name = file.name();
    let mime = file.type_();
    let size = file.size() as u64;

    // Client-side size check
    if size > MAX_FILE_SIZE {
        web_sys::console::warn_1(&format!("File too large: {name} ({size} bytes, max 10MB)").into());
        return;
    }

    // Skip duplicates
    if pending_files.read().iter().any(|f| f.name == name) {
        return;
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
        preview_url,
        status: UploadStatus::Uploading,
        uploaded_path: None,
    });

    wasm_bindgen_futures::spawn_local(async move {
        match api::upload_file(&file).await {
            Ok(resp) => {
                let mut files = pending_files.write();
                if let Some(f) = files.iter_mut().find(|f| f.local_id == id) {
                    f.status = UploadStatus::Done;
                    f.uploaded_path = Some(resp.path);
                }
            }
            Err(e) => {
                let mut files = pending_files.write();
                if let Some(f) = files.iter_mut().find(|f| f.local_id == id) {
                    f.status = UploadStatus::Error(e);
                }
            }
        }
    });
}

fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

#[component]
pub fn MessageInput(agent_id: String) -> Element {
    let mut input_text = use_signal(String::new);
    let mut is_priority = use_signal(|| false);
    let mut pending_files: Signal<Vec<PendingFile>> = use_signal(Vec::new);
    let mut next_file_id = use_signal(|| 0usize);
    let mut is_dragging = use_signal(|| false);

    let mut aid = use_signal(|| agent_id.clone());
    if *aid.read() != agent_id {
        aid.set(agent_id.clone());
        input_text.set(String::new());
        is_priority.set(false);
        revoke_all_object_urls(&pending_files.read());
        pending_files.set(Vec::new());
        next_file_id.set(0);
    }

    // --- Event listener refs for cleanup ---
    let paste_fn: Rc<RefCell<Option<js_sys::Function>>> = use_hook(|| Rc::new(RefCell::new(None)));
    let dragover_fn: Rc<RefCell<Option<js_sys::Function>>> = use_hook(|| Rc::new(RefCell::new(None)));
    let dragleave_fn: Rc<RefCell<Option<js_sys::Function>>> = use_hook(|| Rc::new(RefCell::new(None)));
    let drop_fn: Rc<RefCell<Option<js_sys::Function>>> = use_hook(|| Rc::new(RefCell::new(None)));

    // --- Paste event listener ---
    {
        let paste_fn_ref = paste_fn.clone();
        use_effect(move || {
            let window = web_sys::window().unwrap();
            let document = window.document().unwrap();
            let container_id = format!("message-input-{}", aid.read());

            if let Some(el) = document.get_element_by_id(&container_id) {
                let on_paste = Closure::<dyn FnMut(web_sys::Event)>::new(move |evt: web_sys::Event| {
                    if let Some(clip) = evt.dyn_ref::<web_sys::ClipboardEvent>() {
                        if let Some(dt) = clip.clipboard_data() {
                            if let Some(files) = dt.files() {
                                if files.length() > 0 {
                                    evt.prevent_default();
                                    for i in 0..files.length() {
                                        if let Some(file) = files.get(i) {
                                            process_file(file, pending_files, next_file_id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                });

                let js_fn: js_sys::Function = on_paste.as_ref().unchecked_ref::<js_sys::Function>().clone();
                let _ = el.add_event_listener_with_callback("paste", &js_fn);
                *paste_fn_ref.borrow_mut() = Some(js_fn);
                on_paste.forget();
            }
        });
    }

    // --- Drag-and-drop event listeners ---
    {
        let dragover_ref = dragover_fn.clone();
        let dragleave_ref = dragleave_fn.clone();
        let drop_ref = drop_fn.clone();
        use_effect(move || {
            let window = web_sys::window().unwrap();
            let document = window.document().unwrap();
            let container_id = format!("message-input-{}", aid.read());

            if let Some(el) = document.get_element_by_id(&container_id) {
                let on_dragover = Closure::<dyn FnMut(web_sys::Event)>::new(move |evt: web_sys::Event| {
                    evt.prevent_default();
                    is_dragging.set(true);
                });

                let on_dragleave = Closure::<dyn FnMut(web_sys::Event)>::new(move |_evt: web_sys::Event| {
                    is_dragging.set(false);
                });

                let on_drop = Closure::<dyn FnMut(web_sys::Event)>::new(move |evt: web_sys::Event| {
                    evt.prevent_default();
                    is_dragging.set(false);
                    if let Some(drag) = evt.dyn_ref::<web_sys::DragEvent>() {
                        if let Some(dt) = drag.data_transfer() {
                            if let Some(files) = dt.files() {
                                for i in 0..files.length() {
                                    if let Some(file) = files.get(i) {
                                        process_file(file, pending_files, next_file_id);
                                    }
                                }
                            }
                        }
                    }
                });

                let dov_js: js_sys::Function = on_dragover.as_ref().unchecked_ref::<js_sys::Function>().clone();
                let dlv_js: js_sys::Function = on_dragleave.as_ref().unchecked_ref::<js_sys::Function>().clone();
                let drp_js: js_sys::Function = on_drop.as_ref().unchecked_ref::<js_sys::Function>().clone();

                let _ = el.add_event_listener_with_callback("dragover", &dov_js);
                let _ = el.add_event_listener_with_callback("dragleave", &dlv_js);
                let _ = el.add_event_listener_with_callback("drop", &drp_js);

                *dragover_ref.borrow_mut() = Some(dov_js);
                *dragleave_ref.borrow_mut() = Some(dlv_js);
                *drop_ref.borrow_mut() = Some(drp_js);

                on_dragover.forget();
                on_dragleave.forget();
                on_drop.forget();
            }
        });
    }

    // --- Cleanup all event listeners on unmount ---
    {
        let pf = paste_fn.clone();
        let dov = dragover_fn.clone();
        let dlv = dragleave_fn.clone();
        let drp = drop_fn.clone();
        use_drop(move || {
            revoke_all_object_urls(&pending_files.read());
            if let Some(window) = web_sys::window() {
                if let Some(document) = window.document() {
                    let container_id = format!("message-input-{}", aid.peek());
                    if let Some(el) = document.get_element_by_id(&container_id) {
                        if let Some(f) = pf.borrow().as_ref() {
                            let _ = el.remove_event_listener_with_callback("paste", f);
                        }
                        if let Some(f) = dov.borrow().as_ref() {
                            let _ = el.remove_event_listener_with_callback("dragover", f);
                        }
                        if let Some(f) = dlv.borrow().as_ref() {
                            let _ = el.remove_event_listener_with_callback("dragleave", f);
                        }
                        if let Some(f) = drp.borrow().as_ref() {
                            let _ = el.remove_event_listener_with_callback("drop", f);
                        }
                    }
                }
            }
        });
    }

    // --- File picker handler ---
    let open_file_picker = move |_| {
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        let input_id = format!("file-picker-{}", aid.read());
        if let Some(el) = document.get_element_by_id(&input_id) {
            if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                input.click();
            }
        }
    };

    let on_file_input_change = move |_evt: Event<FormData>| {
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        let input_id = format!("file-picker-{}", aid.read());
        if let Some(el) = document.get_element_by_id(&input_id) {
            if let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() {
                if let Some(files) = input.files() {
                    for i in 0..files.length() {
                        if let Some(file) = files.get(i) {
                            process_file(file, pending_files, next_file_id);
                        }
                    }
                }
                input.set_value(""); // allow re-selecting same file
            }
        }
    };

    // --- Send logic ---
    let has_uploading = pending_files.read().iter().any(|f| f.status == UploadStatus::Uploading);
    let has_errors = pending_files.read().iter().any(|f| matches!(f.status, UploadStatus::Error(_)));
    let can_send = !has_uploading && !has_errors;

    let mut do_send = move || {
        if !can_send {
            return;
        }
        let text = input_text.read().clone();
        let files = pending_files.read().clone();

        // Collect uploaded paths
        let paths: Vec<String> = files
            .iter()
            .filter_map(|f| f.uploaded_path.clone())
            .collect();

        // Build payload: text + file paths
        let mut payload = text;
        for path in &paths {
            if !payload.is_empty() {
                payload.push('\n');
            }
            payload.push_str(path);
        }

        if payload.trim().is_empty() {
            return;
        }

        let id = aid.read().clone();
        let priority = is_priority();
        wasm_bindgen_futures::spawn_local(async move {
            if priority {
                let _ = api::send_priority_message(&id, &payload).await;
            } else {
                let _ = api::send_message(&id, &payload).await;
            }
        });

        input_text.set(String::new());
        revoke_all_object_urls(&pending_files.read());
        pending_files.set(Vec::new());
    };

    let files_snapshot = pending_files.read().clone();
    let container_id = format!("message-input-{}", aid.read());
    let file_picker_id = format!("file-picker-{}", aid.read());

    rsx! {
        div {
            id: "{container_id}",
            class: "p-2 border-t border-gray-700 transition-colors",
            class: if is_dragging() { "bg-blue-900/20 border-blue-500" } else { "" },

            // Attachment preview strip
            if !files_snapshot.is_empty() {
                div {
                    class: "mb-2 flex flex-wrap gap-1.5",
                    for file in files_snapshot.iter() {
                        AttachmentChip {
                            key: "{file.local_id}",
                            file: file.clone(),
                            on_remove: move |local_id: usize| {
                                let mut files = pending_files.write();
                                if let Some(idx) = files.iter().position(|f| f.local_id == local_id) {
                                    if let Some(ref url) = files[idx].preview_url {
                                        let _ = web_sys::Url::revoke_object_url(url);
                                    }
                                    files.remove(idx);
                                }
                            },
                        }
                    }
                }
            }

            textarea {
                class: "w-full bg-gray-800 text-gray-200 text-xs p-2 rounded resize-none border border-gray-600 focus:border-blue-500 focus:outline-none",
                rows: "2",
                placeholder: "Send message...",
                value: "{input_text}",
                oninput: move |evt| input_text.set(evt.value()),
                onkeydown: move |evt| {
                    if evt.key() == Key::Enter && !evt.modifiers().shift() {
                        evt.prevent_default();
                        do_send();
                    }
                },
            }

            div {
                class: "flex items-center justify-between mt-1",
                div {
                    class: "flex items-center gap-1",
                    button {
                        class: "text-xs px-2 py-1 rounded transition-colors",
                        class: if is_priority() { "bg-orange-600 text-white" } else { "bg-gray-700 text-gray-400 hover:bg-gray-600" },
                        onclick: move |_| {
                            let current = is_priority();
                            is_priority.set(!current);
                        },
                        if is_priority() { "Priority ON" } else { "Priority" }
                    }
                    button {
                        class: "text-xs px-2 py-1 text-gray-400 hover:text-white rounded transition-colors",
                        title: "Attach file",
                        onclick: open_file_picker,
                        svg {
                            class: "w-3.5 h-3.5",
                            view_box: "0 0 20 20",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2",
                            path {
                                d: "M15.172 7l-6.586 6.586a2 2 0 102.828 2.828l6.414-6.586a4 4 0 00-5.656-5.656l-6.415 6.585a6 6 0 108.486 8.486L20.5 13",
                            }
                        }
                    }
                }
                button {
                    class: "text-xs px-3 py-1 rounded",
                    class: if can_send { "bg-blue-600 hover:bg-blue-500 text-white" } else { "bg-gray-600 text-gray-400 cursor-not-allowed" },
                    disabled: !can_send,
                    onclick: move |_| do_send(),
                    "Send"
                }
            }

            // Hidden file input
            input {
                r#type: "file",
                multiple: true,
                id: "{file_picker_id}",
                style: "display: none;",
                onchange: on_file_input_change,
            }
        }
    }
}

#[component]
fn AttachmentChip(file: PendingFile, on_remove: EventHandler<usize>) -> Element {
    let size_str = format_file_size(file.size_bytes);
    let ext = file_extension(&file.name).to_uppercase();
    let local_id = file.local_id;

    let (status_class, status_icon) = match &file.status {
        UploadStatus::Uploading => ("text-blue-400 animate-pulse", "..."),
        UploadStatus::Done => ("text-green-400", "ok"),
        UploadStatus::Error(_) => ("text-red-400", "err"),
    };

    rsx! {
        div {
            class: "flex items-center gap-1.5 px-2 py-1 bg-gray-800 rounded border border-gray-600 max-w-[200px]",
            // Thumbnail or extension badge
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
            // Name + size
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
            // Status
            span {
                class: "text-[9px] {status_class}",
                "{status_icon}"
            }
            // Remove
            button {
                class: "text-gray-500 hover:text-red-400 text-xs leading-none",
                onclick: move |_| on_remove.call(local_id),
                "x"
            }
        }
    }
}
