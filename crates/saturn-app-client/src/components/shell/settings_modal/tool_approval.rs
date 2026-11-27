use dioxus::prelude::*;

use super::SettingsSection;
use crate::helpers::errors::report_api_error;
use crate::models::{
    ToastKind, ToastState, ToolApprovalDecision, ToolApprovalRevision, ToolApprovalSettings,
};
use crate::net::api;

const DECISIONS_LIMIT: u32 = 20;

fn parse_api_error(raw: &str) -> String {
    let body = raw.split_once(": ").map(|(_, b)| b).unwrap_or(raw);
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.to_owned())
}

fn clean(rows: &[String]) -> Vec<String> {
    rows.iter()
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
        .collect()
}

fn relative_time(now_secs: i64, then_secs: i64) -> String {
    let d = (now_secs - then_secs).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

fn now_secs() -> i64 {
    (js_sys::Date::now() / 1000.0) as i64
}

#[component]
pub fn ToolApprovalSection() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut mode = use_signal(|| "off".to_string());
    let mut allow = use_signal(Vec::<String>::new);
    let mut deny = use_signal(Vec::<String>::new);
    let mut allow_tools = use_signal(Vec::<String>::new);
    let mut loaded = use_signal(|| false);
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_tool_approval().await {
                Ok(s) => {
                    mode.set(s.mode);
                    allow.set(s.rules.allow);
                    allow_tools.set(s.rules.allow_tools);
                    deny.set(s.rules.deny);
                    loaded.set(true);
                }
                Err(e) => report_api_error(&mut toasts, "Fetch tool approval settings", &e),
            }
        });
    });

    let rev = use_context::<Signal<ToolApprovalRevision>>();
    let decisions = use_resource(move || async move {
        let _ = rev.read().0;
        api::fetch_tool_approval_decisions(DECISIONS_LIMIT).await
    });

    let on_save = move |_| {
        if saving() {
            return;
        }
        saving.set(true);
        error_msg.set(None);
        let mut payload = ToolApprovalSettings {
            mode: mode.read().clone(),
            ..Default::default()
        };
        payload.rules.allow = clean(&allow.read());
        payload.rules.deny = clean(&deny.read());
        payload.rules.allow_tools = clean(&allow_tools.read());
        wasm_bindgen_futures::spawn_local(async move {
            match api::save_tool_approval(&payload).await {
                Ok(stored) => {
                    if let (Ok(mut m), Ok(mut a), Ok(mut t), Ok(mut d)) = (
                        mode.try_write(),
                        allow.try_write(),
                        allow_tools.try_write(),
                        deny.try_write(),
                    ) {
                        *m = stored.mode;
                        *a = stored.rules.allow;
                        *t = stored.rules.allow_tools;
                        *d = stored.rules.deny;
                    }
                    toasts
                        .write()
                        .push(ToastKind::Success, "Tool approval saved");
                }
                Err(e) => {
                    if let Ok(mut em) = error_msg.try_write() {
                        *em = Some(parse_api_error(&e));
                    }
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    rsx! {
        SettingsSection {
            title: "Tool approval",
            description: "Auto applies your rules first, then a cheap-model classifier. Blocked calls return an error to the agent, which adapts; nothing waits on you.",
            if loaded() {
                select {
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-gold",
                    value: "{mode.read()}",
                    onchange: move |evt| mode.set(evt.value()),
                    option { value: "off", "Off" }
                    option { value: "auto", "Auto" }
                }
                RuleList {
                    label: "Allowed command prefixes",
                    placeholder: "e.g. make test",
                    rows: allow,
                }
                RuleList {
                    label: "Allowed MCP tools (exact name)",
                    placeholder: "e.g. mcp_github_list_issues",
                    rows: allow_tools,
                }
                RuleList {
                    label: "Deny patterns (regex, case-insensitive)",
                    placeholder: "e.g. rm\\s+-rf",
                    rows: deny,
                }
                if let Some(ref err) = *error_msg.read() {
                    p { class: "text-xs text-red-400", "{err}" }
                }
                button {
                    class: "self-start text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    class: if saving() { "text-mute/60 border border-gray-700" } else { "text-bg bg-gold hover:bg-amber" },
                    disabled: saving(),
                    onclick: on_save,
                    if saving() { "Saving…" } else { "Save" }
                }
            } else {
                p { class: "text-xs text-mute", "Loading…" }
            }
            h5 {
                class: "text-[11px] font-semibold uppercase tracking-wide text-gray-400 mt-2",
                "Recent decisions"
            }
            match &*decisions.read_unchecked() {
                None => rsx! { p { class: "text-xs text-mute", "Loading…" } },
                Some(Err(_)) => rsx! { p { class: "text-xs text-rose-400", "Could not load decisions." } },
                Some(Ok(rows)) if rows.is_empty() => rsx! { p { class: "text-xs text-mute", "No decisions yet." } },
                Some(Ok(rows)) => rsx! {
                    div {
                        class: "flex flex-col gap-1.5",
                        for row in rows.iter() {
                            DecisionRow { key: "{row.id}", row: row.clone() }
                        }
                    }
                },
            }
        }
    }
}

#[component]
fn RuleList(label: &'static str, placeholder: &'static str, rows: Signal<Vec<String>>) -> Element {
    let mut rows = rows;
    let count = rows.read().len();
    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            div {
                class: "flex items-center justify-between",
                span { class: "text-xs font-medium text-gray-400", "{label}" }
                button {
                    class: "text-[11px] px-2 py-0.5 rounded text-gold hover:bg-gold/10",
                    onclick: move |_| rows.write().push(String::new()),
                    "+ Add"
                }
            }
            for i in 0..count {
                div {
                    key: "{i}",
                    class: "flex gap-2",
                    input {
                        r#type: "text",
                        spellcheck: "false",
                        placeholder: "{placeholder}",
                        class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                        value: "{rows.read()[i]}",
                        oninput: move |evt| {
                            if let Some(slot) = rows.write().get_mut(i) {
                                *slot = evt.value();
                            }
                        },
                    }
                    button {
                        class: "text-mute hover:text-cream px-1",
                        onclick: move |_| {
                            let mut r = rows.write();
                            if i < r.len() {
                                r.remove(i);
                            }
                        },
                        "\u{00d7}"
                    }
                }
            }
        }
    }
}

#[component]
fn DecisionRow(row: ToolApprovalDecision) -> Element {
    let blocked = row.decision == "block";
    let when = relative_time(now_secs(), row.created_at);
    rsx! {
        div {
            class: "flex flex-col gap-0.5 text-[11px] border border-gray-800 rounded px-2 py-1.5",
            div {
                class: "flex items-center gap-2",
                span {
                    class: if blocked { "text-rose-300 font-semibold" } else { "text-gold font-semibold" },
                    if blocked { "BLOCK" } else { "ALLOW" }
                }
                span { class: "text-cream font-mono", "{row.tool}" }
                span { class: "text-mute ml-auto", "{row.source} · {when}" }
            }
            p { class: "text-gray-400 font-mono break-all", "{row.summary}" }
            p { class: "text-mute", "{row.reason}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_error_extracts_json_error_field() {
        let raw = r#"save_tool_approval returned 400: {"error":"invalid deny regex: (["}"#;
        assert_eq!(parse_api_error(raw), "invalid deny regex: ([");
    }

    #[test]
    fn api_error_falls_back_to_body() {
        assert_eq!(parse_api_error("x returned 500: boom"), "boom");
    }

    #[test]
    fn clean_trims_and_drops_blank_rows() {
        let rows = vec![" git status ".to_string(), "  ".to_string()];
        assert_eq!(clean(&rows), vec!["git status"]);
    }

    #[test]
    fn relative_time_buckets() {
        assert_eq!(relative_time(100, 100), "just now");
        assert_eq!(relative_time(300, 100), "3m ago");
        assert_eq!(relative_time(100 + 7200, 100), "2h ago");
        assert_eq!(relative_time(100 + 172800, 100), "2d ago");
    }
}
