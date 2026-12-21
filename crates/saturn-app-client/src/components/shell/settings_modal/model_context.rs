use dioxus::prelude::*;

use crate::components::shell::settings_modal::save_flow::{self, flash_saved, SaveMark};
use crate::models::{
    parse_override_inputs, GlobalContextConfig, ModelContextOverride, ModelContextState, ToastState,
};
use crate::net::api;

/// One model's context overrides, hosted by the provider's Models dropdown.
/// The host picks which editor is `active`; an inactive editor renders nothing
/// but stays mounted, so its draft inputs and any in-flight save survive a
/// selection change. Blank fields fall back to globals.
#[component]
pub fn ModelRowEditor(
    model_key: String,
    concrete_id: String,
    current: Option<ModelContextOverride>,
    global: GlobalContextConfig,
    active: bool,
) -> Element {
    let ed = Editor {
        inputs: use_signal(Inputs::default),
        synced: use_signal(|| None),
        model_context: use_context(),
        toasts: use_context(),
        saving: use_signal(|| false),
        dirty: use_signal(|| false),
        just_saved: use_signal(|| false),
        error_msg: use_signal(|| None),
    };
    let Editor {
        mut inputs,
        mut synced,
        mut model_context,
        mut toasts,
        mut saving,
        mut dirty,
        just_saved,
        mut error_msg,
    } = ed;

    // Dioxus reuses component instances on prop change — resync inputs when the
    // row identity moves or the saved override changes with no pending edits.
    let now = inputs.read().clone();
    let prev = synced.read().clone();
    if should_resync(
        prev.as_ref(),
        &model_key,
        &current,
        now.each_ref().map(String::as_str),
    ) {
        inputs.set(inputs_of(current.as_ref()));
        synced.set(Some((model_key.clone(), current.clone())));
    }

    let title = concrete_id.clone();
    let has_override = current.is_some();
    let [max_val, threshold_val, retain_val, output_val] = inputs.read().clone();

    let save_key = model_key.clone();
    let on_save = move |_| {
        // Serialize saves: an edit during an in-flight save flips `dirty`, and
        // the running loop re-runs after it lands so no field is dropped.
        if saving() {
            dirty.set(true);
            return;
        }
        error_msg.set(None);
        dirty.set(false);
        saving.set(true);
        model_context.write().pending += 1;
        wasm_bindgen_futures::spawn_local(save_loop(save_key.clone(), has_override, ed));
    };

    let reset_key = model_key.clone();
    let on_reset = move |_| {
        if saving() || !has_override {
            return;
        }
        let model = reset_key.clone();
        error_msg.set(None);
        saving.set(true);
        model_context.write().pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            let res = api::delete_model_context(&model).await;
            let ok = finish_write(res, &mut model_context, &mut toasts).await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
            if ok {
                flash_saved(just_saved);
            }
        });
    };

    // Hooks above keep running while hidden; only the markup is skipped.
    if !active {
        return rsx! {};
    }

    let caption = format!(
        "Blank keeps the global {}-token tail",
        fmt_thousands(global.compact_tail_tokens)
    );
    let max_placeholder = fmt_thousands(global.max_tokens);
    let threshold_placeholder = fmt_thousands(global.compact_threshold);
    let output_placeholder = model_context
        .read()
        .discovered
        .get(&model_key)
        .and_then(|d| d.max_output_tokens)
        .map(fmt_thousands)
        .unwrap_or_else(|| "Provider default".into());

    rsx! {
        div {
            class: "sl-model-override-editor flex flex-col border-l border-gray-700 ml-1",
            "data-model-key": "{model_key}",
            div {
                class: "flex items-center gap-2 px-2 py-1.5",
                div {
                    class: "flex items-center gap-2 min-w-0 flex-1 text-left",
                    span {
                        class: "text-xs text-cream font-mono truncate",
                        title: "{model_key}",
                        "{title}"
                    }
                    if has_override {
                        span { class: "text-[10px] text-gold flex-shrink-0", "override" }
                    }
                }
                SaveMark { saving: saving(), just_saved: just_saved() }
                if has_override {
                    button {
                        class: "text-[11px] px-2 py-0.5 rounded text-mute hover:text-cream hover:bg-gray-800 disabled:opacity-30 flex-shrink-0",
                        title: "Remove this model's override",
                        disabled: saving(),
                        onclick: on_reset,
                        "Clear"
                    }
                }
            }
            div {
                    class: "flex flex-col gap-1.5 px-2 pb-2 pt-1",
                    div {
                        class: "flex items-center justify-between gap-3",
                        label { class: "text-[11px] text-gray-400 flex-shrink-0", "Context limit (tokens)" }
                        input {
                            class: "w-28 flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1 focus:outline-none focus:border-gold disabled:opacity-50",
                            r#type: "number",
                            min: "1000",
                            placeholder: "{max_placeholder}",
                            value: "{max_val}",
                            oninput: move |evt| inputs.write()[MAX] = evt.value(),
                            onchange: on_save.clone(),
                        }
                    }
                    div {
                        class: "flex items-center justify-between gap-3",
                        label { class: "text-[11px] text-gray-400 flex-shrink-0", "Compact threshold (tokens)" }
                        input {
                            class: "w-28 flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1 focus:outline-none focus:border-gold disabled:opacity-50",
                            r#type: "number",
                            min: "1000",
                            placeholder: "{threshold_placeholder}",
                            value: "{threshold_val}",
                            oninput: move |evt| inputs.write()[THRESHOLD] = evt.value(),
                            onchange: on_save.clone(),
                        }
                    }
                    div {
                        class: "flex flex-col gap-0.5",
                        div {
                            class: "flex items-center justify-between gap-3",
                            label { class: "text-[11px] text-gray-400 flex-shrink-0", "Retained history %" }
                            input {
                                class: "w-28 flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1 focus:outline-none focus:border-gold disabled:opacity-50",
                                r#type: "number",
                                min: "1",
                                max: "90",
                                title: "% of the compact threshold to keep after a compaction",
                                placeholder: "1–90",
                                value: "{retain_val}",
                                oninput: move |evt| inputs.write()[RETAIN] = evt.value(),
                                onchange: on_save.clone(),
                            }
                        }
                        p { class: "text-[10px] text-gray-500 text-right", "{caption}" }
                    }
                    div {
                        class: "flex items-center justify-between gap-3",
                        label { class: "text-[11px] text-gray-400 flex-shrink-0", "Max output (tokens)" }
                        input {
                            class: "w-28 flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1 focus:outline-none focus:border-gold disabled:opacity-50",
                            r#type: "number",
                            min: "1",
                            title: "Longest reply per request; at most half the context limit",
                            placeholder: "{output_placeholder}",
                            value: "{output_val}",
                            oninput: move |evt| inputs.write()[OUTPUT] = evt.value(),
                            onchange: on_save,
                        }
                    }
                    if let Some(ref err) = *error_msg.read() {
                        p { class: "text-xs text-red-400", "{err}" }
                    }
            }
        }
    }
}

/// Draft fields, indexed by the constants below.
type Inputs = [String; 4];
const MAX: usize = 0;
const THRESHOLD: usize = 1;
const RETAIN: usize = 2;
const OUTPUT: usize = 3;

fn inputs_of(o: Option<&ModelContextOverride>) -> Inputs {
    let field = |get: fn(&ModelContextOverride) -> Option<u64>| opt_to_string(o.and_then(get));
    [
        field(|o| o.max_tokens),
        field(|o| o.compact_threshold),
        field(|o| o.retain_percent.map(u64::from)),
        field(|o| o.max_output_tokens),
    ]
}

/// Whether the editor should overwrite its inputs from `current`. Resync on a
/// row-identity change, or when the saved override moved *and* the user has no
/// uncommitted edits (inputs still equal the last-synced override) — so an
/// in-flight save's refetch never wipes sibling fields the user is mid-editing.
fn should_resync(
    prev: Option<&(String, Option<ModelContextOverride>)>,
    model_key: &str,
    current: &Option<ModelContextOverride>,
    inputs: [&str; 4],
) -> bool {
    match prev {
        None => true,
        Some((prev_key, _)) if prev_key != model_key => true,
        Some((_, prev_current)) => {
            prev_current != current && inputs_of(prev_current.as_ref()) == inputs
        }
    }
}

/// The editor's signals, shared with its detached save loop.
#[derive(Clone, Copy)]
struct Editor {
    inputs: Signal<Inputs>,
    synced: Signal<Option<(String, Option<ModelContextOverride>)>>,
    model_context: Signal<ModelContextState>,
    toasts: Signal<ToastState>,
    saving: Signal<bool>,
    dirty: Signal<bool>,
    just_saved: Signal<bool>,
    error_msg: Signal<Option<String>>,
}

/// Runs the model's save, then re-runs while `dirty` — edits that landed during
/// the in-flight request are coalesced into a follow-up write. The caller has
/// already set `saving` and incremented `pending` for the first pass.
async fn save_loop(model: String, has_override: bool, ed: Editor) {
    let Editor {
        inputs,
        mut synced,
        mut model_context,
        mut toasts,
        mut saving,
        mut dirty,
        just_saved,
        mut error_msg,
    } = ed;
    // Tracks server truth across coalesced re-runs so a clear that lands after
    // a create in the same loop still DELETEs instead of taking the skip branch.
    let mut has_override = has_override;
    let mut committed: Option<Option<ModelContextOverride>> = None;
    let mut first = true;
    loop {
        if !first {
            model_context.write().pending += 1;
        }
        first = false;
        let [max_s, threshold_s, retain_s, output_s] = inputs.read().clone();
        let parsed = {
            let st = model_context.read();
            parse_override_inputs(
                &model,
                &max_s,
                &threshold_s,
                &retain_s,
                &output_s,
                &st.global,
                st.discovered.get(&model),
            )
        };
        match parsed {
            Ok(ovr) => {
                let all_unset = ovr.is_unset();
                if all_unset && !has_override {
                    decrement_pending(&mut model_context);
                    committed = Some(None);
                } else {
                    let res = if all_unset {
                        api::delete_model_context(&model).await
                    } else {
                        api::set_model_context(
                            &model,
                            ovr.max_tokens,
                            ovr.compact_threshold,
                            ovr.retain_percent,
                            ovr.max_output_tokens,
                        )
                        .await
                    };
                    let ok = finish_write(res, &mut model_context, &mut toasts).await;
                    if ok {
                        flash_saved(just_saved);
                        if all_unset {
                            has_override = false;
                            committed = Some(None);
                        } else {
                            has_override = true;
                            committed = Some(Some(ovr));
                        }
                    }
                }
            }
            Err(msg) => {
                decrement_pending(&mut model_context);
                if let Ok(mut e) = error_msg.try_write() {
                    *e = Some(msg);
                }
            }
        }
        let rerun = dirty
            .try_write()
            .map(|mut d| std::mem::replace(&mut *d, false))
            .unwrap_or(false);
        if !rerun {
            break;
        }
    }
    // Advance the resync baseline so a later Clear/edit diffs against what we
    // actually persisted — otherwise an add-then-Clear resurrects the override.
    if let Some(c) = committed {
        let _ = synced.try_write().map(|mut s| *s = Some((model, c)));
    }
    let _ = saving.try_write().map(|mut s| *s = false);
}

fn opt_to_string(v: Option<u64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

/// `30000` → `"30,000"`; groups the integer with thousands separators.
fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Refetch-after-write specialized to the context map: pulls the canonical
/// overrides/global/discovered and adopts them wholesale.
async fn finish_write(
    res: Result<(), String>,
    model_context: &mut Signal<ModelContextState>,
    toasts: &mut Signal<ToastState>,
) -> bool {
    save_flow::finish_write(
        res,
        model_context,
        toasts,
        |st| &mut st.pending,
        api::fetch_model_context,
        |fresh, st| {
            st.overrides = fresh.overrides;
            st.global = fresh.global;
            st.discovered = fresh.discovered;
            st.loaded = true;
        },
        ("Save model context", "Refetch model context"),
    )
    .await
}

fn decrement_pending(model_context: &mut Signal<ModelContextState>) {
    save_flow::decrement_pending(model_context, |st| &mut st.pending);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ovr(max: Option<u64>, threshold: Option<u64>, retain: Option<u8>) -> ModelContextOverride {
        ModelContextOverride {
            max_tokens: max,
            compact_threshold: threshold,
            retain_percent: retain,
            max_output_tokens: None,
        }
    }

    #[test]
    fn fmt_thousands_groups_integers() {
        assert_eq!(fmt_thousands(0), "0");
        assert_eq!(fmt_thousands(999), "999");
        assert_eq!(fmt_thousands(30_000), "30,000");
        assert_eq!(fmt_thousands(200_000), "200,000");
        assert_eq!(fmt_thousands(1_000_000), "1,000,000");
    }

    #[test]
    fn should_resync_adopts_saved_overrides_without_clobbering_drafts() {
        let max = |n| Some(ovr(Some(n), None, None));
        let resync = |prev: Option<(&str, _)>, current, inputs| {
            let prev = prev.map(|(key, saved): (&str, _)| (key.to_string(), saved));
            should_resync(prev.as_ref(), "k", &current, inputs)
        };
        let blank = ["", "", "", ""];
        assert!(resync(None, None, blank), "first mount");
        assert!(resync(Some(("old", None)), None, blank), "identity change");
        assert!(!resync(
            Some(("k", max(1000))),
            max(1000),
            ["1000", "", "", ""]
        ));
        // Inputs still equal the last-synced override: adopt the new one.
        assert!(resync(Some(("k", None)), max(2000), blank));
        // Add persisted (synced advanced), then Clear deleted it: resync clears.
        assert!(resync(Some(("k", max(50000))), None, ["50000", "", "", ""]));
        // A landed save must not wipe sibling fields typed meanwhile.
        assert!(!resync(
            Some(("k", None)),
            max(2000),
            ["2000", "1500", "20", ""]
        ));
        assert!(!resync(
            Some(("k", None)),
            max(2000),
            ["2000", "", "", "8000"]
        ));
        let threshold = Some(ovr(None, Some(1500), None));
        assert!(resync(
            Some(("k", threshold.clone())),
            max(2000),
            ["", "1500", "", ""]
        ));
        assert!(!resync(
            Some(("k", threshold)),
            max(2000),
            ["", "1600", "", ""]
        ));
    }

    #[test]
    fn inputs_follow_the_draft_field_indices() {
        let full = ModelContextOverride {
            max_tokens: Some(1),
            compact_threshold: Some(2),
            retain_percent: Some(3),
            max_output_tokens: Some(4),
        };
        let inputs = inputs_of(Some(&full));
        assert_eq!(inputs[MAX], "1");
        assert_eq!(inputs[THRESHOLD], "2");
        assert_eq!(inputs[RETAIN], "3");
        assert_eq!(inputs[OUTPUT], "4");
    }
}
