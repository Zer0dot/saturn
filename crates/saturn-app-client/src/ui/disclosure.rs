//! Collapsible `<details>` region whose open state persists per key.
//! Children stay mounted while collapsed, so staged edits inside survive.
use dioxus::prelude::*;

const STORAGE_PREFIX: &str = "saturn_ui_disclosure_";

#[cfg(target_arch = "wasm32")]
fn storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|window| window.local_storage().ok().flatten())
}

#[cfg(target_arch = "wasm32")]
fn read(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

#[cfg(target_arch = "wasm32")]
fn write(key: &str, value: &str) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(key, value);
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static MEMORY: std::cell::RefCell<std::collections::HashMap<String, String>> =
        Default::default();
}

#[cfg(not(target_arch = "wasm32"))]
fn read(key: &str) -> Option<String> {
    MEMORY.with(|memory| memory.borrow().get(key).cloned())
}

#[cfg(not(target_arch = "wasm32"))]
fn write(key: &str, value: &str) {
    MEMORY.with(|memory| memory.borrow_mut().insert(key.into(), value.into()));
}

/// The remembered open state for `key`, if one was stored and is valid.
pub fn stored_open(key: &str) -> Option<bool> {
    match read(&format!("{STORAGE_PREFIX}{key}"))?.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

pub fn store_open(key: &str, open: bool) {
    write(
        &format!("{STORAGE_PREFIX}{key}"),
        if open { "1" } else { "0" },
    );
}

#[component]
pub fn Disclosure(
    id: String,
    /// Persistence key; shared keys share open state across surfaces.
    storage_key: String,
    title: String,
    /// One-line state shown in the header.
    summary: String,
    #[props(default)] default_open: bool,
    children: Element,
) -> Element {
    let mut open = use_signal(|| stored_open(&storage_key).unwrap_or(default_open));
    let is_open = open();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-disclosure.css") }
        details { class: "ui-disclosure", id, open: is_open,
            summary { class: "ui-disclosure-summary", aria_expanded: is_open.to_string(),
                onclick: move |event: MouseEvent| {
                    event.prevent_default();
                    let next = !open();
                    open.set(next);
                    store_open(&storage_key, next);
                },
                span { class: "ui-disclosure-chev", aria_hidden: "true", "›" }
                span { class: "ui-disclosure-title", "{title}" }
                span { class: "ui-disclosure-meta", "{summary}" }
            }
            div { class: "ui-disclosure-body", {children} }
        }
    }
}
