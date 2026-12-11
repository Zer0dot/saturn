use dioxus::prelude::*;

use crate::components::shell::settings_modal::save_flow::{self, flash_saved};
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
    let mut model_context = use_context::<Signal<ModelContextState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);
    let mut dirty = use_signal(|| false);
    let just_saved = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut max_input = use_signal(String::new);
    let mut threshold_input = use_signal(String::new);
    let mut retain_input = use_signal(String::new);
    let mut output_input = use_signal(String::new);
    // Dioxus reuses component instances on prop change — resync inputs when the
    // row identity moves or the saved override changes with no pending edits.
    let mut synced: Signal<Option<(String, Option<ModelContextOverride>)>> = use_signal(|| None);

    let max_now = max_input.read().clone();
    let threshold_now = threshold_input.read().clone();
    let retain_now = retain_input.read().clone();
    let output_now = output_input.read().clone();
    let prev = synced.read().clone();
    if should_resync(
        prev.as_ref(),
        &model_key,
        &current,
        (&max_now, &threshold_now, &retain_now, &output_now),
    ) {
        output_input.set(opt_to_string(
            current.as_ref().and_then(|o| o.max_output_tokens),
        ));
        max_input.set(opt_to_string(current.as_ref().and_then(|o| o.max_tokens)));
        threshold_input.set(opt_to_string(
            current.as_ref().and_then(|o| o.compact_threshold),
        ));
        retain_input.set(opt_to_string(
            current
                .as_ref()
                .and_then(|o| o.retain_percent.map(u64::from)),
        ));
        synced.set(Some((model_key.clone(), current.clone())));
    }

    let title = concrete_id.clone();
    let has_override = current.is_some();

    let max_val = max_input.read().clone();
    let threshold_val = threshold_input.read().clone();
    let retain_val = retain_input.read().clone();
    let output_val = output_input.read().clone();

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
        wasm_bindgen_futures::spawn_local(save_loop(
            save_key.clone(),
            has_override,
            SaveSignals {
                max_input,
                threshold_input,
                retain_input,
                output_input,
                model_context,
                toasts,
                saving,
                dirty,
                just_saved,
                error_msg,
                synced,
            },
        ));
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
                span {
                    class: "w-4 text-center text-xs flex-shrink-0",
                    if saving() {
                        span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
                    } else if just_saved() {
                        span { class: "text-gold", title: "Saved", "✓" }
                    }
                }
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
                            oninput: move |evt| max_input.set(evt.value()),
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
                            oninput: move |evt| threshold_input.set(evt.value()),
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
                                oninput: move |evt| retain_input.set(evt.value()),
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
                            oninput: move |evt| output_input.set(evt.value()),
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

/// Whether the editor should overwrite its inputs from `current`. Resync on a
/// row-identity change, or when the saved override moved *and* the user has no
/// uncommitted edits (inputs still equal the last-synced override) — so an
/// in-flight save's refetch never wipes sibling fields the user is mid-editing.
fn should_resync(
    prev: Option<&(String, Option<ModelContextOverride>)>,
    model_key: &str,
    current: &Option<ModelContextOverride>,
    inputs: (&str, &str, &str, &str),
) -> bool {
    let Some((prev_key, prev_current)) = prev else {
        return true;
    };
    if prev_key != model_key {
        return true;
    }
    if prev_current == current {
        return false;
    }
    let (max, threshold, retain, output) = inputs;
    max == opt_to_string(prev_current.as_ref().and_then(|o| o.max_tokens))
        && threshold == opt_to_string(prev_current.as_ref().and_then(|o| o.compact_threshold))
        && retain
            == opt_to_string(
                prev_current
                    .as_ref()
                    .and_then(|o| o.retain_percent.map(u64::from)),
            )
        && output == opt_to_string(prev_current.as_ref().and_then(|o| o.max_output_tokens))
}

/// Grouped signals threaded into `save_loop` (keeps the arg list sane).
struct SaveSignals {
    max_input: Signal<String>,
    threshold_input: Signal<String>,
    retain_input: Signal<String>,
    output_input: Signal<String>,
    model_context: Signal<ModelContextState>,
    toasts: Signal<ToastState>,
    saving: Signal<bool>,
    dirty: Signal<bool>,
    just_saved: Signal<bool>,
    error_msg: Signal<Option<String>>,
    synced: Signal<Option<(String, Option<ModelContextOverride>)>>,
}

/// Runs the model's save, then re-runs while `dirty` — edits that landed during
/// the in-flight request are coalesced into a follow-up write. The caller has
/// already set `saving` and incremented `pending` for the first pass.
async fn save_loop(model: String, has_override: bool, sig: SaveSignals) {
    let SaveSignals {
        max_input,
        threshold_input,
        retain_input,
        output_input,
        mut model_context,
        mut toasts,
        mut saving,
        mut dirty,
        just_saved,
        mut error_msg,
        mut synced,
    } = sig;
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
        let max_s = max_input.read().clone();
        let threshold_s = threshold_input.read().clone();
        let retain_s = retain_input.read().clone();
        let output_s = output_input.read().clone();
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
    fn should_resync_on_first_mount_and_identity_change() {
        assert!(should_resync(None, "k", &None, ("", "", "", "")));
        let prev = ("old".to_string(), None);
        assert!(should_resync(Some(&prev), "new", &None, ("", "", "", "")));
    }

    #[test]
    fn should_resync_skips_when_override_unchanged() {
        let cur = Some(ovr(Some(1000), None, None));
        let prev = ("k".to_string(), cur.clone());
        assert!(!should_resync(Some(&prev), "k", &cur, ("1000", "", "", "")));
    }

    #[test]
    fn should_resync_when_override_changed_and_inputs_clean() {
        // Inputs still equal the last-synced override → safe to adopt the new one.
        let prev = ("k".to_string(), None);
        let next = Some(ovr(Some(2000), None, None));
        assert!(should_resync(Some(&prev), "k", &next, ("", "", "", "")));
    }

    #[test]
    fn should_resync_clears_inputs_on_reset_after_add() {
        // Add persisted an override (synced advanced to Some); Clear deletes it,
        // so current→None while inputs still hold the saved value — resync clears.
        let prev = ("k".to_string(), Some(ovr(Some(50000), None, None)));
        assert!(should_resync(
            Some(&prev),
            "k",
            &None,
            ("50000", "", "", "")
        ));
    }

    #[test]
    fn should_resync_blocks_clobber_of_mid_edit_siblings() {
        // Save of field 1 lands (override now has max); user has typed threshold
        // and retain that aren't committed yet — those inputs must survive.
        let prev = ("k".to_string(), None);
        let next = Some(ovr(Some(2000), None, None));
        assert!(!should_resync(
            Some(&prev),
            "k",
            &next,
            ("2000", "1500", "20", "")
        ));
    }

    #[test]
    fn should_resync_keeps_an_uncommitted_output_limit() {
        let prev = ("k".to_string(), None);
        let next = Some(ovr(Some(2000), None, None));
        assert!(!should_resync(
            Some(&prev),
            "k",
            &next,
            ("2000", "", "", "8000")
        ));
    }
}
