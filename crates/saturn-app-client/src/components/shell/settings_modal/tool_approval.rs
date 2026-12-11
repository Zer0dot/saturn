use dioxus::prelude::*;

use super::SettingsSection;
use crate::helpers::errors::report_api_error;
use crate::models::{
    clean_rules as clean, relative_time, save_error_message as parse_api_error, JevCutoffs,
    ModelsState, ProviderKeysState, SecondLayerSettings, TierModelsState, ToastKind, ToastState,
    ToolApprovalDecision, ToolApprovalRevision, ToolApprovalRules, ToolApprovalSettings,
    ToolApprovalUpdate, CHEAP_MODEL, DECISIONS_LIMIT,
};
use crate::net::api;
use saturn_app_client::surfaces::settings::jev_thresholds::JevThresholds;
use saturn_app_client::surfaces::settings::tool_approval::{
    decisions_summary, rules_summary, section, JUDGE_INSTRUCTIONS_HELP, JUDGE_INSTRUCTIONS_LABEL,
    JUDGE_INSTRUCTIONS_UNREADABLE,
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
    judge_instructions: Signal<Option<String>>,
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
        if let Ok(mut draft) = self.judge_instructions.try_write() {
            *draft = None;
        }
        if let Ok(mut stored) = self.stored.try_write() {
            *stored = Some(s);
        }
    }

    fn update(&self, loaded: &ToolApprovalSettings) -> Result<ToolApprovalUpdate, String> {
        let jev_cutoffs = if loaded.second_layer.is_some() {
            *self.cutoffs.read()
        } else {
            loaded.cutoffs()
        };
        let rules = ToolApprovalRules {
            allow: clean(&self.allow.read()),
            allow_tools: clean(&self.allow_tools.read()),
            deny: clean(&self.deny.read()),
        };
        ToolApprovalUpdate::new(
            loaded,
            self.mode.read().clone(),
            rules,
            self.layer.read().clone(),
            jev_cutoffs,
        )
        .with_judge_instructions(loaded, self.judge_instructions.read().as_deref())
    }
}

/// Blocking is only stated as current fact in Auto; in Off nothing is judged.
fn unreadable_note(what: &str, error: Option<&str>, auto: bool) -> String {
    let error = error.unwrap_or("unknown error");
    let effect = if auto {
        "calls that need judgment are blocked meanwhile."
    } else {
        "in Auto, calls that need judgment would be blocked meanwhile."
    };
    format!("{what} could not be loaded ({error}). Editing is off until they load; {effect}")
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
        judge_instructions: use_signal(|| None),
        stored: use_signal(|| None::<ToolApprovalSettings>),
    };
    let Form {
        mut mode,
        allow,
        allow_tools,
        deny,
        layer,
        cutoffs,
        mut judge_instructions,
        stored,
    } = form;
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut load_error = use_signal(|| false);
    let mut load_revision = use_signal(|| 0_u32);
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let jev_key = provider_keys.read().summary.jev;

    use_effect(move || {
        let _ = load_revision();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_tool_approval().await {
                Ok(s) => form.apply(s),
                Err(e) => {
                    if let Ok(mut failed) = load_error.try_write() {
                        *failed = true;
                    }
                    report_api_error(&mut toasts, "Fetch tool approval settings", &e);
                }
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
        let payload = match form.update(&loaded) {
            Ok(payload) => payload,
            Err(error) => {
                error_msg.set(Some(error));
                return;
            }
        };
        error_msg.set(None);
        if payload.is_empty() {
            judge_instructions.set(None);
            return;
        }
        saving.set(true);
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
    // Numbers follow the stages a call really passes through in Auto.
    let auto = mode.read().as_str() == "auto";
    let (rules_note, layer_note) = match &*stored.read() {
        Some(s) => (
            s.rules
                .is_none()
                .then(|| unreadable_note("Rules", s.rules_error.as_deref(), auto)),
            s.second_layer.is_none().then(|| {
                unreadable_note(
                    "Second-layer settings",
                    s.second_layer_error.as_deref(),
                    auto,
                )
            }),
        ),
        None => (None, None),
    };
    let loaded = stored.read().is_some();
    let (instructions, instructions_unreadable) = match stored.read().as_ref() {
        Some(settings) => (
            settings.readable_judge_instructions().map(|text| {
                judge_instructions
                    .read()
                    .clone()
                    .unwrap_or_else(|| text.into())
            }),
            settings.judge_instructions_error.is_some(),
        ),
        None => (None, false),
    };
    let rules_readable = rules_note.is_none();
    let (jev_n, llm_n) = stage_numbers(auto && rules_readable, jev_key, layer.read().enabled);
    let rules_header = if !rules_readable {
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
            if loaded {
                div {
                    class: "sl-field",
                    label { class: "sl-label", r#for: "legacy-tool-approval-mode", "Approval mode" }
                    select {
                        id: "legacy-tool-approval-mode",
                        class: "w-full px-3 py-2 text-sm focus:outline-none",
                        value: "{mode.read()}",
                        onchange: move |evt| mode.set(evt.value()),
                        option { value: "off", "Off" }
                        option { value: "auto", "Auto" }
                    }
                }
                div {
                    class: "sl-pipeline",
                    Stage { marker: if auto { 1 } else { 0 }, plain: !auto, title: "Rules", hint: "Checked first",
                        Disclosure { id: "legacy-tool-approval-rules", storage_key: section::RULES, title: "Rule lists",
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
                        if auto && rules_readable {
                            p { class: "sl-next", "↓ No rule decides" }
                        }
                    }
                    if let Some(note) = layer_note {
                        Stage { marker: 0, plain: !auto, title: "Judgment", hint: "Unavailable",
                            p { class: "text-xs text-red-400", "{note}" }
                        }
                    } else {
                        SecondLayerControls { layer, cutoffs, jev_key, auto, jev_n, llm_n }
                    }
                    if let Some(warning) = unroutable {
                        p { class: "text-xs text-red-400", style: "margin:0 0 16px;", "{warning}" }
                    }
                    if auto {
                        div {
                            class: "sl-decision",
                            b { "Decision" }
                        }
                    }
                }
                if let Some(text) = instructions {
                    div {
                        class: "sl-field",
                        label { class: "sl-label", r#for: "legacy-judge-instructions", "{JUDGE_INSTRUCTIONS_LABEL}" }
                        textarea { id: "legacy-judge-instructions", rows: "4",
                            class: "w-full min-w-0 px-3 py-2 text-sm focus:outline-none",
                            style: "resize:vertical;", aria_describedby: "legacy-judge-instructions-help", spellcheck: "false", value: text,
                            disabled: saving(),
                            oninput: move |evt| if !saving() { judge_instructions.set(Some(evt.value())); },
                        }
                        p { id: "legacy-judge-instructions-help", class: "sl-note", "{JUDGE_INSTRUCTIONS_HELP}" }
                    }
                } else if instructions_unreadable {
                    p { class: "text-xs text-red-400", role: "alert", "{JUDGE_INSTRUCTIONS_UNREADABLE} Reopen Settings to retry." }
                }
                if let Some(ref err) = *error_msg.read() {
                    p { class: "text-xs text-red-400", role: "alert", "{err}" }
                }
                button {
                    class: "self-start text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50",
                    class: if saving() { "text-mute/60 border border-gray-700" } else { "text-bg bg-gold hover:bg-amber" },
                    r#type: "button",
                    disabled: saving(),
                    onclick: on_save,
                    if saving() { "Saving…" } else { "Save" }
                }
            } else if load_error() {
                p { class: "text-xs text-red-400", role: "alert", "Could not load tool approval settings." }
                button { class: "sl-action self-start", r#type: "button",
                    onclick: move |_| { load_error.set(false); load_revision += 1; }, "Retry tool approval"
                }
            } else {
                p { class: "sl-note", "Loading…" }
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

/// Stage numbers for (Jev, LLM second layer); 0 means the stage is not part
/// of the current path and gets no number. Rules are always stage 1 in Auto.
/// Jev only runs with a key; the LLM layer only runs when it is on.
fn stage_numbers(auto: bool, jev_key: bool, llm_on: bool) -> (u8, u8) {
    if !auto {
        return (0, 0);
    }
    let jev = if jev_key { 2 } else { 0 };
    let llm = match (jev_key, llm_on) {
        (_, false) => 0,
        (true, true) => 3,
        (false, true) => 2,
    };
    (jev, llm)
}

/// One step of the judgment order. `plain` (mode is not Auto) drops the rail
/// and marker but keeps the controls; `marker == 0` marks a step calls skip.
#[component]
fn Stage(
    marker: u8,
    plain: bool,
    title: &'static str,
    hint: &'static str,
    children: Element,
) -> Element {
    rsx! {
        div {
            class: "sl-stage",
            "data-plain": if plain { "true" } else { "false" },
            if !plain {
                if marker > 0 {
                    span { class: "sl-stage-n", "{marker}" }
                } else {
                    span { class: "sl-stage-n", "data-off": "true" }
                }
            }
            div {
                class: "sl-stage-head",
                h4 { "{title}" }
                span { "{hint}" }
            }
            {children}
        }
    }
}

fn toggle_second_layer(
    on: bool,
    jev_key: bool,
    mut layer: Signal<SecondLayerSettings>,
    mut cutoffs: Signal<JevCutoffs>,
    mut other_mode: Signal<Option<JevCutoffs>>,
) {
    // The toggle must not rewrite invisible cutoffs when there is no key.
    if jev_key {
        let now = *cutoffs.read();
        let previous = other_mode.replace(Some(now));
        cutoffs.set(now.after_toggle(on, previous));
    }
    layer.write().enabled = on;
}

/// Jev cutoffs, then the LLM layer's toggle and model picker, as the stages a
/// call passes after the rules.
#[component]
fn SecondLayerControls(
    layer: Signal<SecondLayerSettings>,
    cutoffs: Signal<JevCutoffs>,
    jev_key: bool,
    auto: bool,
    jev_n: u8,
    llm_n: u8,
) -> Element {
    let mut layer = layer;
    let mut cutoffs = cutoffs;
    let other_mode = use_signal(|| None::<JevCutoffs>);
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
    let toggle = move |on| toggle_second_layer(on, jev_key, layer, cutoffs, other_mode);
    rsx! {
        if jev_key {
            Stage { marker: jev_n, plain: !auto, title: "Jev", hint: "Scores each call 0–1",
                JevThresholds {
                    cutoffs: *cutoffs.read(),
                    llm_on: current.enabled,
                    hide_toggle: true,
                    on_cutoffs: move |next| cutoffs.set(next),
                    on_toggle: toggle,
                }
            }
        }
        Stage { marker: llm_n, plain: !auto, title: "LLM second layer", hint: "Optional",
            label {
                class: "flex items-center gap-2 text-xs text-gray-300 cursor-pointer",
                input {
                    r#type: "checkbox",
                    checked: current.enabled,
                    onchange: move |evt| toggle(evt.checked()),
                }
                "Enabled"
            }
            select {
                class: "w-full text-xs px-2 py-1.5 focus:outline-none disabled:opacity-50",
                aria_label: "Second-layer model",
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
            if !jev_key && !current.enabled {
                p {
                    class: "text-[11px] text-amber-400/80",
                    if auto {
                        "No Jev key and the second layer is off: every call that needs judgment is blocked."
                    } else {
                        "No Jev key and the second layer is off: in Auto, every call that needs judgment would be blocked."
                    }
                }
            }
            if !jev_key {
                p {
                    class: "text-[11px] text-mute",
                    "Add a Jev (TypeSafe) key under Models & providers for fast first-pass scoring."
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
            class: "sl-decision-row",
            div {
                class: "sl-decision-meta",
                span {
                    "data-decision": if blocked { "block" } else { "allow" },
                    if blocked { "Blocked" } else { "Allowed" }
                }
                span { class: "text-cream font-mono", "{row.tool}" }
                span { class: "text-mute ml-auto", "{row.provenance()} · {when}" }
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
    fn legacy_llm_toggle_only_writes_cutoffs_with_a_jev_key() {
        fn fixture() -> Element {
            let form = Form {
                mode: use_signal(|| "auto".into()),
                allow: use_signal(Vec::new),
                allow_tools: use_signal(Vec::new),
                deny: use_signal(Vec::new),
                layer: use_signal(SecondLayerSettings::default),
                cutoffs: use_signal(JevCutoffs::default),
                judge_instructions: use_signal(|| None),
                stored: use_signal(|| None),
            };
            let other_mode = use_signal(|| None);
            let loaded: ToolApprovalSettings = serde_json::from_value(serde_json::json!({
                "mode": "auto", "rules": {}, "judge_instructions": "",
                "second_layer": {"enabled": true, "model": "cheap"},
                "jev_allow_below": 0.10, "jev_block_at": 0.90,
            }))
            .unwrap();
            form.apply(loaded.clone());

            toggle_second_layer(false, false, form.layer, form.cutoffs, other_mode);
            assert_eq!(
                serde_json::to_value(form.update(&loaded).unwrap()).unwrap(),
                serde_json::json!({"second_layer": {"enabled": false, "model": "cheap"}}),
            );
            assert!(other_mode.read().is_none());

            toggle_second_layer(false, true, form.layer, form.cutoffs, other_mode);
            assert_eq!(
                serde_json::to_value(form.update(&loaded).unwrap()).unwrap(),
                serde_json::json!({
                    "second_layer": {"enabled": false, "model": "cheap"}, "jev_block_at": 0.50,
                }),
            );
            let saved_off = ToolApprovalSettings {
                second_layer: Some(form.layer.read().clone()),
                jev_block_at: form.cutoffs.read().block_at,
                ..loaded
            };
            form.apply(saved_off.clone());
            toggle_second_layer(true, true, form.layer, form.cutoffs, other_mode);
            assert_eq!(
                serde_json::to_value(form.update(&saved_off).unwrap()).unwrap(),
                serde_json::json!({
                    "second_layer": {"enabled": true, "model": "cheap"}, "jev_block_at": 0.90,
                }),
            );
            rsx! {}
        }
        VirtualDom::new(fixture).rebuild_in_place();
    }

    #[test]
    fn stages_are_numbered_only_when_a_call_really_passes_them() {
        // Off: controls stay, but nothing is presented as a running pipeline.
        assert_eq!(stage_numbers(false, true, true), (0, 0));
        // Auto with Jev and the LLM layer: rules 1, Jev 2, LLM 3.
        assert_eq!(stage_numbers(true, true, true), (2, 3));
        // Jev alone decides; the LLM layer is shown but not numbered.
        assert_eq!(stage_numbers(true, true, false), (2, 0));
        // No Jev key: the LLM judges right after the rules.
        assert_eq!(stage_numbers(true, false, true), (0, 2));
        // Neither: judgment is blocked, so no judgment stage is numbered.
        assert_eq!(stage_numbers(true, false, false), (0, 0));
    }
}
