use dioxus::prelude::*;

use crate::components::shell::ModalBackdrop;
use crate::models::{ToastKind, ToastState};
use crate::net::api;

/// `(wire_protocol value, human label)` for the protocol dropdown. Mirrors
/// Saturn's `VALID_WIRE_PROTOCOLS`; `openai` (Chat Completions) is the default
/// and covers every gateway we ship presets for.
const WIRE_PROTOCOLS: &[(&str, &str)] = &[
    ("openai", "OpenAI (chat completions)"),
    ("openai_resp", "OpenAI (responses)"),
    ("anthropic", "Anthropic"),
    ("gemini", "Gemini"),
];

/// `(label, base_url)` quick-fills. base_url carries the trailing slash Saturn
/// normalizes to anyway, and the `/v1/` segment the discovery probe appends
/// `models` onto. Convenience only — the user can edit or ignore.
const PRESETS: &[(&str, &str)] = &[
    ("OpenCode Zen", "https://opencode.ai/zen/v1/"),
    ("OpenCode Go", "https://opencode.ai/zen/go/v1/"),
    ("OpenRouter", "https://openrouter.ai/api/v1/"),
    // http/localhost — only reachable where the SSRF bypass env is set (dev /
    // self-hosted). Rejected by the https-only guard on the hosted deployment.
    ("Ollama (local)", "http://localhost:11434/v1/"),
];

#[component]
pub fn AddProviderModal(on_close: EventHandler<()>, on_saved: EventHandler<()>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut display_name = use_signal(String::new);
    let mut base_url = use_signal(String::new);
    let mut wire_protocol = use_signal(|| "openai".to_string());
    let mut api_key = use_signal(String::new);

    // Discovery + selection.
    let mut testing = use_signal(|| false);
    let mut test_msg = use_signal(|| None::<(bool, String)>); // (ok, message)
    let mut discovered = use_signal(Vec::<String>::new);
    // Chosen models as (model_id, display_label); label defaults to model_id
    // and is editable in the selected list below.
    let mut chosen = use_signal(Vec::<(String, String)>::new);
    let mut manual_id = use_signal(String::new);

    let mut saving = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);

    let test_ready = !base_url.read().trim().is_empty() && !api_key.read().trim().is_empty();
    let save_ready = !display_name.read().trim().is_empty()
        && !base_url.read().trim().is_empty()
        && !api_key.read().trim().is_empty()
        && !chosen.read().is_empty();

    // --- test / discover -----------------------------------------------------
    let do_test = move |_| {
        if testing() || !test_ready {
            return;
        }
        let base = base_url.read().trim().to_string();
        let key = api_key.read().trim().to_string();
        testing.set(true);
        test_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::test_custom_provider(&base, &key).await {
                Ok(res) => {
                    let msg = if res.ok {
                        format!("Connected — {} model(s) found", res.models.len())
                    } else {
                        res.error.clone().unwrap_or_else(|| {
                            "No model list returned — add models manually".into()
                        })
                    };
                    if let Ok(mut d) = discovered.try_write() {
                        *d = res.models.clone();
                    }
                    if let Ok(mut t) = test_msg.try_write() {
                        *t = Some((res.ok, msg));
                    }
                }
                Err(e) => {
                    if let Ok(mut t) = test_msg.try_write() {
                        *t = Some((false, e));
                    }
                }
            }
            if let Ok(mut s) = testing.try_write() {
                *s = false;
            }
        });
    };

    // --- save ----------------------------------------------------------------
    let do_save = move |_| {
        if saving() || !save_ready {
            return;
        }
        let name = display_name.read().trim().to_string();
        let base = base_url.read().trim().to_string();
        let proto = wire_protocol.read().clone();
        let key = api_key.read().trim().to_string();
        let models = chosen.read().clone();
        saving.set(true);
        error.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            let provider_id = match api::create_custom_provider(&name, &base, &proto, &key).await {
                Ok(id) => id,
                Err(e) => {
                    if let Ok(mut em) = error.try_write() {
                        *em = Some(friendly_error(&e));
                    }
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                    return;
                }
            };
            // Provider exists now. Attach each model; collect failures rather
            // than aborting — a duplicate or one bad id shouldn't discard the
            // provider the user just created.
            let mut failed = Vec::<String>::new();
            for (model_id, label) in &models {
                if let Err(e) = api::add_custom_model(&provider_id, model_id, label).await {
                    failed.push(format!("{model_id}: {}", friendly_error(&e)));
                }
            }
            if failed.is_empty() {
                toasts
                    .write()
                    .push(ToastKind::Success, format!("Added provider “{name}”"));
            } else {
                toasts.write().push(
                    ToastKind::Error,
                    format!(
                        "Provider added, but {} model(s) failed: {}",
                        failed.len(),
                        failed.join("; ")
                    ),
                );
            }
            on_saved.call(());
        });
    };

    let testing_now = testing();
    let saving_now = saving();
    let discovered_list = discovered.read().clone();
    let chosen_list = chosen.read().clone();

    rsx! {
        ModalBackdrop {
            on_close: move |_| on_close.call(()),
            // z-[60] so it stacks above the open Settings modal (z-50).
            backdrop_class: "fixed inset-0 bg-black/50 z-[60] flex items-center justify-center".to_string(),
            div {
                class: "relative shadow-2xl w-[460px] max-h-[88vh] flex flex-col",
                style: "background-color: rgba(20,26,36,0.92); backdrop-filter: blur(8px); border: 1px solid rgba(212,168,87,0.55); border-radius: 2px;",
                span { class: "brk tl" }
                span { class: "brk tr" }
                span { class: "brk bl" }
                span { class: "brk br" }
                // Header
                div {
                    class: "flex items-center justify-between p-4 border-b border-gray-700",
                    div {
                        class: "flex items-center gap-2",
                        span { class: "w-1.5 h-1.5 bg-gold", style: "border-radius: 1px;" }
                        h3 {
                            class: "font-mono text-[11px] text-cream font-bold",
                            style: "letter-spacing: 0.22em;",
                            "ADD CUSTOM PROVIDER"
                        }
                    }
                    button {
                        class: "text-mute hover:text-cream text-lg leading-none",
                        onclick: move |_| on_close.call(()),
                        "\u{00d7}"
                    }
                }
                // Body
                div {
                    class: "flex-1 overflow-y-auto p-4 flex flex-col gap-3",
                    p {
                        class: "text-xs text-gray-500",
                        "Register an OpenAI-compatible endpoint (OpenCode, OpenRouter, a cloud Ollama, …). Its key is stored separately from the API keys above."
                    }

                    // Presets
                    div {
                        class: "flex flex-wrap gap-1.5",
                        for (label, url) in PRESETS {
                            button {
                                class: "text-[11px] px-2 py-1 rounded border border-gray-700 text-mute hover:text-cream hover:border-gold/50",
                                onclick: {
                                    let url = url.to_string();
                                    let label = label.to_string();
                                    // A preset is a full identity pick (name + URL), so always
                                    // override the name — clicking Zen then Go must land on "Go".
                                    move |_| {
                                        base_url.set(url.clone());
                                        display_name.set(label.clone());
                                    }
                                },
                                "{label}"
                            }
                        }
                    }

                    // Display name
                    LabeledField { label: "Display name" }
                    input {
                        r#type: "text",
                        autocomplete: "off",
                        spellcheck: "false",
                        placeholder: "e.g. OpenCode Go",
                        class: INPUT_CLASS,
                        value: "{display_name.read()}",
                        oninput: move |e| display_name.set(e.value()),
                    }

                    // Base URL
                    LabeledField { label: "Base URL" }
                    input {
                        r#type: "text",
                        autocomplete: "off",
                        spellcheck: "false",
                        placeholder: "https://host/v1/",
                        class: INPUT_CLASS,
                        value: "{base_url.read()}",
                        oninput: move |e| base_url.set(e.value()),
                    }

                    // Wire protocol
                    LabeledField { label: "Wire protocol" }
                    select {
                        class: INPUT_CLASS,
                        value: "{wire_protocol.read()}",
                        onchange: move |e| wire_protocol.set(e.value()),
                        for (val, label) in WIRE_PROTOCOLS {
                            option {
                                value: "{val}",
                                selected: *val == *wire_protocol.read(),
                                "{label}"
                            }
                        }
                    }

                    // API key
                    LabeledField { label: "API key" }
                    input {
                        r#type: "password",
                        autocomplete: "off",
                        spellcheck: "false",
                        placeholder: "Paste provider key…",
                        class: "{INPUT_CLASS} font-mono",
                        value: "{api_key.read()}",
                        oninput: move |e| api_key.set(e.value()),
                    }

                    // Test connection
                    div {
                        class: "flex items-center gap-2 pt-1",
                        button {
                            class: "text-xs px-3 py-1.5 rounded border border-gold/50 text-gold hover:bg-gold/10 disabled:opacity-40",
                            disabled: testing_now || !test_ready,
                            onclick: do_test,
                            if testing_now { "Testing…" } else { "Test connection" }
                        }
                        if let Some((ok, ref msg)) = *test_msg.read() {
                            span {
                                class: if ok { "text-[11px] text-emerald-400" } else { "text-[11px] text-amber-400/90" },
                                {if ok { format!("✓ {msg}") } else { format!("⚠ {msg}") }}
                            }
                        }
                    }

                    // Discovered models (checkboxes)
                    if !discovered_list.is_empty() {
                        div {
                            class: "flex flex-col gap-1 border-t border-gray-800 pt-2",
                            span { class: "text-[10px] uppercase tracking-wide text-gray-400", "Discovered models" }
                            div {
                                class: "flex flex-col gap-0.5 max-h-32 overflow-y-auto",
                                for m in discovered_list.iter() {
                                    {
                                        let mid = m.clone();
                                        let is_checked = chosen_list.iter().any(|(id, _)| id == &mid);
                                        rsx! {
                                            label {
                                                class: "flex items-center gap-2 text-xs text-cream cursor-pointer hover:bg-gray-800/40 px-1 py-0.5 rounded",
                                                input {
                                                    r#type: "checkbox",
                                                    checked: is_checked,
                                                    onchange: {
                                                        let mid = mid.clone();
                                                        move |e: Event<FormData>| {
                                                            let mut c = chosen.write();
                                                            if e.value() == "true" {
                                                                if !c.iter().any(|(id, _)| id == &mid) {
                                                                    c.push((mid.clone(), mid.clone()));
                                                                }
                                                            } else {
                                                                c.retain(|(id, _)| id != &mid);
                                                            }
                                                        }
                                                    },
                                                }
                                                span { class: "font-mono", "{mid}" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Manual add
                    div {
                        class: "flex items-end gap-2 border-t border-gray-800 pt-2",
                        div {
                            class: "flex-1 flex flex-col gap-1",
                            span { class: "text-[10px] uppercase tracking-wide text-gray-400", "Add model by id" }
                            input {
                                r#type: "text",
                                autocomplete: "off",
                                spellcheck: "false",
                                placeholder: "model-id (e.g. glm-5.1)",
                                class: INPUT_CLASS,
                                value: "{manual_id.read()}",
                                oninput: move |e| manual_id.set(e.value()),
                                onkeydown: move |e: KeyboardEvent| {
                                    if e.key() == Key::Enter {
                                        e.prevent_default();
                                        let id = manual_id.read().trim().to_string();
                                        if !id.is_empty() && !chosen.read().iter().any(|(m, _)| m == &id) {
                                            chosen.write().push((id.clone(), id));
                                            manual_id.set(String::new());
                                        }
                                    }
                                },
                            }
                        }
                        button {
                            class: "text-xs px-3 py-1.5 rounded border border-gray-700 text-mute hover:text-cream hover:border-gray-600 flex-shrink-0",
                            onclick: move |_| {
                                let id = manual_id.read().trim().to_string();
                                if !id.is_empty() && !chosen.read().iter().any(|(m, _)| m == &id) {
                                    chosen.write().push((id.clone(), id));
                                    manual_id.set(String::new());
                                }
                            },
                            "Add"
                        }
                    }

                    // Selected models — editable labels + remove
                    if !chosen_list.is_empty() {
                        div {
                            class: "flex flex-col gap-1 border-t border-gray-800 pt-2",
                            span { class: "text-[10px] uppercase tracking-wide text-gray-400", "Selected — {chosen_list.len()}" }
                            for (idx, (mid, label)) in chosen_list.iter().enumerate() {
                                div {
                                    class: "flex items-center gap-2",
                                    span { class: "text-xs font-mono text-mute w-32 truncate flex-shrink-0", "{mid}" }
                                    input {
                                        r#type: "text",
                                        placeholder: "display label",
                                        class: "{INPUT_CLASS} flex-1",
                                        value: "{label}",
                                        oninput: {
                                            move |e: Event<FormData>| {
                                                if let Some(entry) = chosen.write().get_mut(idx) {
                                                    entry.1 = e.value();
                                                }
                                            }
                                        },
                                    }
                                    button {
                                        class: "text-[11px] px-2 py-1 rounded text-rose-300 hover:text-rose-200 hover:bg-rose-900/40 flex-shrink-0",
                                        onclick: move |_| { chosen.write().remove(idx); },
                                        "\u{00d7}"
                                    }
                                }
                            }
                        }
                    }

                    if let Some(ref err) = *error.read() {
                        p { class: "text-xs text-red-400", "{err}" }
                    }
                }
                // Footer
                div {
                    class: "flex justify-end gap-2 p-4 border-t border-gray-700",
                    button {
                        class: "text-xs px-3 py-1.5 rounded border border-gray-700 text-mute hover:text-cream",
                        onclick: move |_| on_close.call(()),
                        "Cancel"
                    }
                    button {
                        class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                        class: if saving_now || !save_ready { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                        disabled: saving_now || !save_ready,
                        onclick: do_save,
                        if saving_now { "Saving…" } else { "Save provider" }
                    }
                }
            }
        }
    }
}

const INPUT_CLASS: &str = "w-full bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold";

#[component]
fn LabeledField(label: String) -> Element {
    rsx! {
        span { class: "text-[10px] uppercase tracking-wide text-gray-400 -mb-2", "{label}" }
    }
}

/// Strip the `net::api` error envelope (`"create_custom_provider returned 400:
/// {json}"`) down to the human bit. Saturn's error body is flat
/// `{ "error": <message>, "code": <code> }`; pull `error`, else the status
/// tail, else the raw string.
fn friendly_error(raw: &str) -> String {
    if let Some(idx) = raw.find('{') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw[idx..]) {
            if let Some(msg) = v.get("error").and_then(|m| m.as_str()) {
                return msg.to_string();
            }
        }
    }
    raw.rsplit_once(": ")
        .map(|(_, tail)| tail.to_string())
        .unwrap_or_else(|| raw.to_string())
}
