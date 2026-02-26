use dioxus::prelude::*;
use serde_json::Value;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use crate::helpers::format::{relative_time, truncate_text};
use crate::helpers::hooks::use_tick;
use crate::helpers::markdown::render_markdown;
use crate::models::{HistoryEntry, HistoryStreamState, SimState};
use crate::net::api;

#[component]
pub fn HistoryView(agent_id: String) -> Element {
    let sim = use_context::<Signal<SimState>>();
    let batch_size = sim.read().params.history_batch_size;

    let mut entries = use_signal(Vec::<HistoryEntry>::new);
    let mut offset = use_signal(|| 0u32);
    let mut all_loaded = use_signal(|| false);
    let mut loading = use_signal(|| false);
    let mut initial_loaded = use_signal(|| false);
    let mut needs_scroll_bottom = use_signal(|| false);
    let mut history_stream = use_context::<Signal<HistoryStreamState>>();
    let mut is_at_bottom = use_signal(|| true);
    let mut current_agent = use_signal(String::new);

    let tick = use_tick(10_000);

    // Reset state when agent changes (component is reused, not remounted)
    if *current_agent.read() != agent_id {
        current_agent.set(agent_id.clone());
        entries.set(Vec::new());
        offset.set(0);
        all_loaded.set(false);
        loading.set(false);
        initial_loaded.set(false);
        needs_scroll_bottom.set(false);
        is_at_bottom.set(true);
    }

    // Initial fetch (re-runs when current_agent changes)
    let _initial = use_resource(move || {
        let id = current_agent.read().clone();
        async move {
            if id.is_empty() || initial_loaded() {
                return;
            }
            loading.set(true);
            match api::fetch_history(&id, batch_size, 0).await {
                Ok(batch) => {
                    if (batch.len() as u32) < batch_size {
                        all_loaded.set(true);
                    }
                    let len = batch.len() as u32;
                    entries.set(batch);
                    offset.set(len);
                    initial_loaded.set(true);
                    needs_scroll_bottom.set(true);
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("fetch_history failed: {e}").into());
                }
            }
            loading.set(false);
        }
    });

    // Scroll to bottom after browser layout via requestAnimationFrame.
    // use_effect fires after Dioxus's vdom commit but before browser layout,
    // so scrollHeight isn't accurate yet. rAF defers to after layout/paint.
    use_effect(move || {
        if needs_scroll_bottom() {
            needs_scroll_bottom.set(false);
            let cb = Closure::once(|| {
                scroll_to_bottom("history-scroll-container");
            });
            let window = web_sys::window().unwrap();
            let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
            cb.forget();
        }
    });

    // Drain SSE buffer for matching entries
    let aid_drain = agent_id.clone();
    use_effect(move || {
        let buf = history_stream.read().buffer.clone();
        if buf.is_empty() || !initial_loaded() {
            return;
        }

        let current = entries.read().clone();
        let last_ts = current.last().map(|e| e.created_at).unwrap_or(0.0);
        let matching: Vec<HistoryEntry> = buf
            .iter()
            .filter(|(id, entry)| {
                id == &aid_drain
                    && entry.created_at >= last_ts
                    && !current.contains(entry)
            })
            .map(|(_, entry)| entry.clone())
            .collect();

        // Only write (and trigger re-run) if this agent actually has buffered entries;
        // writing when nothing changes would loop forever on other agents' entries.
        if buf.iter().any(|(id, _)| id == &aid_drain) {
            history_stream.write().buffer.retain(|(id, _)| id != &aid_drain);
        }

        if !matching.is_empty() {
            let new_count = matching.len() as u32;
            entries.write().extend(matching);
            offset.set(offset() + new_count);
            if is_at_bottom() {
                needs_scroll_bottom.set(true);
            }
        }
    });

    let aid2 = agent_id.clone();
    let onscroll = move |_evt: Event<ScrollData>| {
        // Check scroll position
        let window = web_sys::window().unwrap();
        let document = window.document().unwrap();
        if let Some(el) = document.get_element_by_id("history-scroll-container") {
            let scroll_top = el.scroll_top();
            let client_height = el.client_height();
            let scroll_height = el.scroll_height();
            let at_bottom = scroll_top + client_height >= scroll_height - 30;
            is_at_bottom.set(at_bottom);
            if scroll_top < 40 && !all_loaded() && !loading() {
                let id = aid2.clone();
                loading.set(true);
                wasm_bindgen_futures::spawn_local(async move {
                    let current_offset = offset();
                    let bs = batch_size;
                    let old_height = {
                        let window = web_sys::window().unwrap();
                        let document = window.document().unwrap();
                        document
                            .get_element_by_id("history-scroll-container")
                            .map(|el| el.scroll_height())
                            .unwrap_or(0)
                    };

                    match api::fetch_history(&id, bs, current_offset).await {
                        Ok(batch) => {
                            if (batch.len() as u32) < bs {
                                all_loaded.set(true);
                            }
                            let new_count = batch.len() as u32;
                            // Prepend older entries
                            let mut combined = batch;
                            combined.extend(entries.read().iter().cloned());
                            entries.set(combined);
                            offset.set(current_offset + new_count);

                            // Restore scroll position after prepend
                            gloo_timers::future::TimeoutFuture::new(30).await;
                            let window = web_sys::window().unwrap();
                            let document = window.document().unwrap();
                            if let Some(el) = document.get_element_by_id("history-scroll-container") {
                                let new_height = el.scroll_height();
                                el.set_scroll_top(new_height - old_height);
                            }
                        }
                        Err(e) => {
                            web_sys::console::warn_1(
                                &format!("fetch_history (load more) failed: {e}").into(),
                            );
                        }
                    }
                    loading.set(false);
                });
            }
        }
    };

    let entry_list = entries.read().clone();
    let t = tick;

    rsx! {
        div {
            id: "history-scroll-container",
            class: "h-full overflow-y-auto p-2",
            onscroll: onscroll,

            if loading() && !initial_loaded() {
                p { class: "text-xs text-gray-500 text-center py-4", "Loading history..." }
            }

            if loading() && initial_loaded() {
                p { class: "text-xs text-gray-500 text-center py-1", "Loading older messages..." }
            }

            if entry_list.is_empty() && !loading() {
                p { class: "text-xs text-gray-500 text-center py-4", "No history" }
            }

            for (i, entry) in entry_list.iter().enumerate() {
                HistoryRow {
                    key: "{i}",
                    entry: entry.clone(),
                    tick: t,
                }
            }
        }
    }
}

fn scroll_to_bottom(id: &str) {
    let window = web_sys::window().unwrap();
    let document = window.document().unwrap();
    if let Some(el) = document.get_element_by_id(id) {
        let html_el: web_sys::HtmlElement = el.unchecked_into();
        html_el.set_scroll_top(html_el.scroll_height());
    }
}

#[component]
fn HistoryRow(entry: HistoryEntry, tick: u64) -> Element {
    let mut expanded = use_signal(|| false);
    let _ = tick; // triggers re-render so relative_time recomputes

    let (role_color, role_label) = match entry.role.as_str() {
        "System" => ("text-gray-500", "SYS"),
        "User" => ("text-blue-400", "USR"),
        "Assistant" => ("text-green-400", "AST"),
        "Tool" => ("text-amber-400", "TOOL"),
        _ => ("text-gray-400", &*entry.role),
    };

    let time_str = relative_time(entry.created_at);

    // System and Tool entries are collapsed by default
    let default_collapsed = matches!(entry.role.as_str(), "System" | "Tool");
    let is_collapsed = if default_collapsed { !expanded() } else { false };

    rsx! {
        div {
            class: "mb-2 p-2 bg-gray-800 rounded text-xs",
            // Header
            div {
                class: "flex items-center justify-between mb-1",
                div {
                    class: "flex items-center gap-2",
                    span {
                        class: "font-bold {role_color}",
                        "{role_label}"
                    }
                    span { class: "text-gray-500", "{time_str}" }
                }
                if default_collapsed {
                    button {
                        class: "text-gray-500 hover:text-gray-300 text-xs",
                        onclick: move |_| {
                            let current = expanded();
                            expanded.set(!current);
                        },
                        if is_collapsed { "+" } else { "-" }
                    }
                }
            }
            // Content
            if !is_collapsed {
                div {
                    class: "text-gray-300 break-words",
                    {render_content(&entry.content, &entry.role)}
                }
            }
        }
    }
}

fn should_render_markdown(role: &str) -> bool {
    matches!(role, "Assistant" | "User")
}

fn render_content(value: &Value, role: &str) -> Element {
    match value {
        Value::String(s) => {
            if should_render_markdown(role) {
                render_markdown(s)
            } else {
                rsx! { p { class: "whitespace-pre-wrap", "{s}" } }
            }
        }
        Value::Object(map) => {
            // Single object — check for known keys
            if let Some(text) = map.get("Text").or(map.get("text")) {
                let text_str = text.as_str().unwrap_or("");
                return if should_render_markdown(role) {
                    render_markdown(text_str)
                } else {
                    rsx! { p { class: "whitespace-pre-wrap", "{text_str}" } }
                };
            }
            if let Some(_tc) = map.get("ToolCall").or(map.get("tool_call")) {
                return render_tool_call(value);
            }
            if let Some(_tr) = map.get("ToolResponse").or(map.get("tool_response")) {
                return render_tool_response(value);
            }
            // Fallback: render as JSON
            let json_str = serde_json::to_string_pretty(value).unwrap_or_default();
            rsx! {
                pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap", "{json_str}" }
            }
        }
        Value::Array(arr) => {
            rsx! {
                for (i, item) in arr.iter().enumerate() {
                    {render_array_item(item, role, i)}
                }
            }
        }
        Value::Null => rsx! {
            p { class: "text-gray-500 italic", "(empty)" }
        },
        _ => {
            let s = value.to_string();
            rsx! {
                p { class: "whitespace-pre-wrap", "{s}" }
            }
        }
    }
}

fn render_array_item(item: &Value, role: &str, _index: usize) -> Element {
    match item {
        Value::Object(map) => {
            if map.contains_key("Text") || map.contains_key("text") {
                let text = map
                    .get("Text")
                    .or(map.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                return if should_render_markdown(role) {
                    rsx! { div { class: "mb-1", {render_markdown(text)} } }
                } else {
                    rsx! { p { class: "whitespace-pre-wrap mb-1", "{text}" } }
                };
            }
            if map.contains_key("ToolCall") || map.contains_key("tool_call") {
                return render_tool_call(item);
            }
            if map.contains_key("ToolResponse") || map.contains_key("tool_response") {
                return render_tool_response(item);
            }
            // Fallback
            let json_str = serde_json::to_string_pretty(item).unwrap_or_default();
            rsx! {
                pre { class: "text-gray-400 text-xs overflow-x-auto whitespace-pre-wrap mb-1", "{json_str}" }
            }
        }
        Value::String(s) => {
            if should_render_markdown(role) {
                rsx! { div { class: "mb-1", {render_markdown(s)} } }
            } else {
                rsx! { p { class: "whitespace-pre-wrap mb-1", "{s}" } }
            }
        }
        _ => {
            render_content(item, role)
        }
    }
}

fn render_tool_call(value: &Value) -> Element {
    let tc = value
        .get("ToolCall")
        .or(value.get("tool_call"))
        .cloned()
        .unwrap_or(Value::Null);

    let fn_name = tc
        .get("fn_name")
        .or(tc.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let args = tc
        .get("fn_arguments")
        .or(tc.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);

    let args_str = if args.is_null() {
        String::new()
    } else {
        serde_json::to_string_pretty(&args).unwrap_or_default()
    };

    let display_args = truncate_text(&args_str, 200);

    rsx! {
        div {
            class: "mb-1 p-1.5 bg-gray-700 rounded",
            div {
                class: "flex items-center gap-1",
                span { class: "text-amber-300 font-mono font-bold text-xs", "{fn_name}" }
                span { class: "text-gray-500 text-xs", "()" }
            }
            if !args_str.is_empty() {
                pre {
                    class: "text-gray-400 text-xs mt-1 overflow-x-auto whitespace-pre-wrap max-h-32 overflow-y-auto",
                    "{display_args}"
                }
            }
        }
    }
}

fn render_tool_response(value: &Value) -> Element {
    let tr = value
        .get("ToolResponse")
        .or(value.get("tool_response"))
        .cloned()
        .unwrap_or(Value::Null);

    let content = tr
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let display = truncate_text(content, 300);

    rsx! {
        div {
            class: "mb-1 p-1.5 bg-gray-700/50 rounded",
            span { class: "text-amber-400 text-xs font-mono", "tool result" }
            pre {
                class: "text-gray-400 text-xs mt-1 overflow-x-auto whitespace-pre-wrap max-h-24 overflow-y-auto",
                "{display}"
            }
        }
    }
}
