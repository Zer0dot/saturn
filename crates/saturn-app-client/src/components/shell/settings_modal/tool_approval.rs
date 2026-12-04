use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::SettingsSection;
use crate::helpers::errors::report_api_error;
use crate::models::{
    clean_rules as clean, judgment_summary, parse_cutoff, relative_time,
    save_error_message as parse_api_error, Handle, JevCutoffs, ModelsState, ProviderKeysState,
    SecondLayerSettings, TierModelsState, ToastKind, ToastState, ToolApprovalDecision,
    ToolApprovalRevision, ToolApprovalRules, ToolApprovalSettings, ToolApprovalUpdate, CHEAP_MODEL,
    DECISIONS_LIMIT,
};
use crate::net::api;
use saturn_app_client::surfaces::settings::tool_approval::{
    decisions_summary, judgment_summary_line, mode_summary, rules_summary, section,
};
use saturn_app_client::ui::Disclosure;

fn now_secs() -> i64 {
    (js_sys::Date::now() / 1000.0) as i64
}

/// The editable form plus the settings it was loaded from.
#[derive(Clone, Copy)]
struct Form {
    mode: Signal<String>,
    allow: Signal<Vec<String>>,
    allow_tools: Signal<Vec<String>>,
    deny: Signal<Vec<String>>,
    layer: Signal<SecondLayerSettings>,
    cutoffs: Signal<JevCutoffs>,
    stored: Signal<Option<ToolApprovalSettings>>,
}

impl Form {
    /// `try_write` because a save can land after the modal closed.
    fn apply(mut self, s: ToolApprovalSettings) {
        if let Ok(mut m) = self.mode.try_write() {
            m.clone_from(&s.mode);
        }
        if let Some(rules) = &s.rules {
            if let (Ok(mut a), Ok(mut t), Ok(mut d)) = (
                self.allow.try_write(),
                self.allow_tools.try_write(),
                self.deny.try_write(),
            ) {
                a.clone_from(&rules.allow);
                t.clone_from(&rules.allow_tools);
                d.clone_from(&rules.deny);
            }
        }
        if let Some(layer) = &s.second_layer {
            if let Ok(mut l) = self.layer.try_write() {
                l.clone_from(layer);
            }
        }
        if let Ok(mut c) = self.cutoffs.try_write() {
            *c = s.cutoffs();
        }
        if let Ok(mut stored) = self.stored.try_write() {
            *stored = Some(s);
        }
    }
}

fn unreadable_note(what: &str, error: Option<&str>) -> String {
    let error = error.unwrap_or("unknown error");
    format!(
        "{what} could not be loaded ({error}). Editing is off until they load; \
         calls that need judgment are blocked meanwhile."
    )
}

#[component]
pub fn ToolApprovalSection() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let form = Form {
        mode: use_signal(|| "off".to_string()),
        allow: use_signal(Vec::<String>::new),
        allow_tools: use_signal(Vec::<String>::new),
        deny: use_signal(Vec::<String>::new),
        layer: use_signal(SecondLayerSettings::default),
        cutoffs: use_signal(|| JevCutoffs::defaults(true)),
        stored: use_signal(|| None::<ToolApprovalSettings>),
    };
    let Form {
        mut mode,
        allow,
        allow_tools,
        deny,
        layer,
        cutoffs,
        stored,
    } = form;
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let jev_key = provider_keys.read().summary.jev;
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();

    use_effect(move || {
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_tool_approval().await {
                Ok(s) => form.apply(s),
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
        let Some(loaded) = stored.read().clone() else {
            return;
        };
        let jev_cutoffs = if loaded.second_layer.is_some() {
            *cutoffs.read()
        } else {
            loaded.cutoffs()
        };
        let rules = ToolApprovalRules {
            allow: clean(&allow.read()),
            allow_tools: clean(&allow_tools.read()),
            deny: clean(&deny.read()),
        };
        let payload = ToolApprovalUpdate::new(
            &loaded,
            mode.read().clone(),
            rules,
            layer.read().clone(),
            jev_cutoffs,
        );
        saving.set(true);
        error_msg.set(None);
        wasm_bindgen_futures::spawn_local(async move {
            match api::save_tool_approval(&payload).await {
                Ok(saved) => {
                    form.apply(saved);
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

    let unroutable = stored
        .read()
        .as_ref()
        .and_then(|s| s.second_layer_unroutable.clone());
    let (rules_note, layer_note) = match &*stored.read() {
        Some(s) => (
            s.rules
                .is_none()
                .then(|| unreadable_note("Rules", s.rules_error.as_deref())),
            s.second_layer
                .is_none()
                .then(|| unreadable_note("Second-layer settings", s.second_layer_error.as_deref())),
        ),
        None => (None, None),
    };
    let loaded = stored.read().is_some();
    let mode_header = mode_summary(&mode.read());
    let judgment_header = {
        let current = layer.read();
        let label = layer_label(&models_registry.read(), &tier_models.read(), &current.model);
        let line = judgment_summary_line(
            jev_key,
            layer_note
                .is_none()
                .then_some((current.enabled, label.as_str())),
        );
        if unroutable.is_some() {
            format!("{line} · model unavailable")
        } else {
            line
        }
    };
    let rules_header = if rules_note.is_some() {
        "Unreadable".to_string()
    } else {
        rules_summary(&allow.read(), &allow_tools.read(), &deny.read())
    };
    let decisions_header = match &*decisions.read_unchecked() {
        None => "Loading…".to_string(),
        Some(Err(_)) => "Unavailable".into(),
        Some(Ok(rows)) => decisions_summary(
            rows.len(),
            rows.iter().filter(|row| row.decision == "block").count(),
        ),
    };

    rsx! {
        SettingsSection {
            title: "Tool approval",
            description: "Auto applies your rules first, then Jev (with a Jev key) and an LLM second layer. Blocked calls return an error to the agent, which adapts; nothing waits on you.",
            if loaded {
                Disclosure { id: "legacy-tool-approval-mode", storage_key: section::MODE, title: "Mode",
                    summary: mode_header, default_open: true,
                    select {
                        class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md text-sm text-gray-200 focus:outline-none focus:border-gold",
                        value: "{mode.read()}",
                        onchange: move |evt| mode.set(evt.value()),
                        option { value: "off", "Off" }
                        option { value: "auto", "Auto" }
                    }
                }
                Disclosure { id: "legacy-tool-approval-judgment", storage_key: section::JUDGMENT, title: "Judgment",
                    summary: judgment_header,
                    if let Some(note) = layer_note {
                        p { class: "text-xs text-red-400", "{note}" }
                    } else {
                        SecondLayerControls { layer, cutoffs, jev_key }
                    }
                    if let Some(warning) = unroutable {
                        p { class: "text-xs text-red-400", "{warning}" }
                    }
                }
                Disclosure { id: "legacy-tool-approval-rules", storage_key: section::RULES, title: "Rules",
                    summary: rules_header,
                    if let Some(note) = rules_note {
                        p { class: "text-xs text-red-400", "{note}" }
                    } else {
                        div {
                            class: "flex flex-col gap-3",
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
                        }
                    }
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
            Disclosure { id: "legacy-tool-approval-decisions", storage_key: section::DECISIONS, title: "Recent decisions",
                summary: decisions_header, default_open: true,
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
}

fn layer_label(models: &ModelsState, tiers: &TierModelsState, model: &str) -> String {
    if model == CHEAP_MODEL {
        let cheap = &tiers.tiers.cheap;
        let label = models
            .picker_label_for(cheap)
            .unwrap_or_else(|| cheap.clone());
        return format!("cheap tier ({label})");
    }
    models
        .picker_label_for(model)
        .unwrap_or_else(|| model.to_string())
}

/// Toggle and model picker for the LLM layer, with what the choice means.
#[component]
fn SecondLayerControls(
    layer: Signal<SecondLayerSettings>,
    cutoffs: Signal<JevCutoffs>,
    jev_key: bool,
) -> Element {
    let mut layer = layer;
    let models_registry = use_context::<Signal<ModelsState>>();
    let tier_models = use_context::<Signal<TierModelsState>>();
    let current = layer.read().clone();
    let (grouped, current_label, listed) = {
        let reg = models_registry.read();
        (
            reg.dispatchable_grouped(),
            reg.picker_label_for(&current.model)
                .unwrap_or_else(|| current.model.clone()),
            reg.dispatchable_ids().contains(&current.model),
        )
    };
    let cheap = tier_models.read().tiers.cheap.clone();
    let cheap_label = models_registry
        .read()
        .picker_label_for(&cheap)
        .unwrap_or(cheap);
    let pinned_missing = current.model != CHEAP_MODEL && !listed;
    let summary = judgment_summary(jev_key, &current);
    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            if jev_key {
                JevThresholds { layer, cutoffs }
            } else {
                label {
                    class: "flex items-center gap-2 text-xs text-gray-300 cursor-pointer",
                    input {
                        r#type: "checkbox",
                        checked: current.enabled,
                        onchange: move |evt| layer.write().enabled = evt.checked(),
                    }
                    "LLM second layer"
                }
            }
            select {
                class: "w-full bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold disabled:opacity-50",
                disabled: !current.enabled,
                value: "{current.model}",
                onchange: move |evt| layer.write().model = evt.value(),
                option {
                    value: CHEAP_MODEL,
                    selected: current.model == CHEAP_MODEL,
                    "Cheap tier ({cheap_label})"
                }
                if pinned_missing {
                    option {
                        value: "{current.model}",
                        selected: true,
                        disabled: true,
                        "{current_label} (no key)"
                    }
                }
                for (group_label, entries) in grouped.iter() {
                    optgroup {
                        label: "{group_label}",
                        for (id, label) in entries.iter() {
                            option {
                                value: "{id}",
                                selected: id == &current.model,
                                "{label}"
                            }
                        }
                    }
                }
            }
            match summary {
                Some(text) => rsx! { p { class: "text-[11px] text-mute", "{text}" } },
                None => rsx! {
                    p {
                        class: "text-[11px] text-amber-400/80",
                        "No Jev key and the second layer is off: every call that needs judgment is blocked."
                    }
                },
            }
            if !jev_key {
                p {
                    class: "text-[11px] text-mute",
                    "Add a Jev (TypeSafe) key under Providers & Models for fast first-pass scoring."
                }
            }
        }
    }
}

const ALLOW_RANGE: &str = "jev-allow-range";
const BLOCK_RANGE: &str = "jev-block-range";
const ALLOW_NUM: &str = "jev-allow-below";
const BLOCK_NUM: &str = "jev-block-at";

/// Writes `value` into the input `id` when the DOM holds a rejected or clamped
/// value the virtual DOM would not re-send.
fn sync_input(id: &str, value: f64) {
    let input = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok());
    if let Some(input) = input {
        let value = value.to_string();
        if input.value() != value {
            input.set_value(&value);
        }
    }
}

fn sync_all(c: JevCutoffs) {
    sync_input(ALLOW_RANGE, c.allow_below);
    sync_input(ALLOW_NUM, c.allow_below);
    sync_input(BLOCK_RANGE, c.block_at);
    sync_input(BLOCK_NUM, c.block_at);
}

/// Jev's allow/block cutoffs on one zoned bar, with the LLM layer toggle.
#[component]
fn JevThresholds(layer: Signal<SecondLayerSettings>, cutoffs: Signal<JevCutoffs>) -> Element {
    let mut layer = layer;
    let mut cutoffs = cutoffs;
    let mut other_mode = use_signal(|| None::<JevCutoffs>);
    let mut from_stack = use_signal(|| false);
    let mut error = use_signal(|| None::<&'static str>);
    let llm_on = layer.read().enabled;
    let c = *cutoffs.read();
    let allow_edge = if llm_on { c.allow_below } else { c.block_at };
    let width = |w: f64| format!("width: {:.1}%", w.max(0.0) * 100.0);
    let mut commit = move |handle: Handle, raw: String, typed: bool| {
        let current = *cutoffs.read();
        match parse_cutoff(&raw) {
            Some(v) => {
                let next = current.drag(handle, v, llm_on, !typed && *from_stack.read());
                error.set(None);
                cutoffs.set(next);
                sync_all(next);
            }
            None if typed => {
                error.set(Some("Enter a number from 0 to 1."));
                sync_all(current);
            }
            None => sync_all(current),
        }
    };
    let mut grab = move || {
        let c = *cutoffs.read();
        from_stack.set(c.allow_below == c.block_at);
    };
    let toggle = move |_| {
        let on = !layer.read().enabled;
        let current = *cutoffs.read();
        let previous = *other_mode.read();
        other_mode.set(Some(current));
        let next = current.after_toggle(on, previous);
        error.set(None);
        cutoffs.set(next);
        sync_all(next);
        layer.write().enabled = on;
    };
    let invalid = error.read().is_some();
    rsx! {
        div {
            class: "jev-picker",
            div {
                class: "jev-picker-head",
                h4 { class: "jev-picker-title", "Jev thresholds" }
                label { class: "jev-toggle-label", r#for: "jev-llm-toggle", "LLM second layer" }
                button {
                    id: "jev-llm-toggle",
                    r#type: "button",
                    class: "jev-toggle",
                    aria_pressed: "{llm_on}",
                    onclick: toggle,
                    span { class: "jev-toggle-knob" }
                }
            }
            div {
                class: "jev-track",
                div {
                    class: "jev-bar",
                    div { class: "jev-zone jev-zone-allow", style: width(allow_edge) }
                    div { class: "jev-zone jev-zone-judge", style: width(c.block_at - allow_edge) }
                    div { class: "jev-zone jev-zone-block", style: width(1.0 - c.block_at) }
                }
                if llm_on {
                    input {
                        id: ALLOW_RANGE,
                        class: "jev-range",
                        r#type: "range",
                        min: "0",
                        max: "1",
                        step: "0.01",
                        aria_label: "Jev allows below",
                        aria_valuetext: "Allow below {c.allow_below}",
                        value: "{c.allow_below}",
                        onpointerdown: move |_| grab(),
                        onkeydown: move |_| grab(),
                        oninput: move |evt| commit(Handle::Allow, evt.value(), false),
                    }
                }
                input {
                    id: BLOCK_RANGE,
                    class: "jev-range",
                    r#type: "range",
                    min: "0",
                    max: "1",
                    step: "0.01",
                    aria_label: "Jev blocks at or above",
                    aria_valuetext: "Block at {c.block_at} or above",
                    value: "{c.block_at}",
                    onpointerdown: move |_| grab(),
                    onkeydown: move |_| grab(),
                    oninput: move |evt| commit(Handle::Block, evt.value(), false),
                }
            }
            div {
                class: "jev-legend",
                if llm_on {
                    label {
                        class: "jev-key",
                        r#for: ALLOW_NUM,
                        span { class: "jev-swatch jev-swatch-allow" }
                        "Allow <"
                    }
                    input {
                        id: ALLOW_NUM,
                        class: "jev-num",
                        r#type: "number",
                        min: "0",
                        max: "1",
                        step: "0.01",
                        aria_invalid: "{invalid}",
                        aria_describedby: if invalid { "jev-error" },
                        value: "{c.allow_below}",
                        onchange: move |evt| commit(Handle::Allow, evt.value(), true),
                    }
                    span {
                        class: "jev-key",
                        span { class: "jev-swatch jev-swatch-judge" }
                        "LLM"
                    }
                }
                label {
                    class: "jev-key",
                    r#for: BLOCK_NUM,
                    span { class: "jev-swatch jev-swatch-block" }
                    "Block ≥"
                }
                input {
                    id: BLOCK_NUM,
                    class: "jev-num",
                    r#type: "number",
                    min: "0",
                    max: "1",
                    step: "0.01",
                    aria_invalid: "{invalid}",
                    aria_describedby: if invalid { "jev-error" },
                    value: "{c.block_at}",
                    onchange: move |evt| commit(Handle::Block, evt.value(), true),
                }
                button {
                    r#type: "button",
                    class: "jev-reset",
                    onclick: move |_| {
                        let defaults = JevCutoffs::defaults(llm_on);
                        error.set(None);
                        cutoffs.set(defaults);
                        sync_all(defaults);
                    },
                    "Reset"
                }
                if let Some(message) = *error.read() {
                    span { id: "jev-error", class: "jev-error", role: "alert", "{message}" }
                }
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
                span { class: "text-mute ml-auto", "{row.provenance()} · {when}" }
            }
            p { class: "text-gray-400 font-mono break-all", "{row.summary}" }
            p { class: "text-mute", "{row.reason}" }
        }
    }
}
