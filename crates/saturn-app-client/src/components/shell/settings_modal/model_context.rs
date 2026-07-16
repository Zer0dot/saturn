use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{
    parse_override_inputs, GlobalContextConfig, ModelContextOverride, ModelContextState, ToastState,
};
use crate::net::api;

/// One model's context overrides, rendered under a provider group. A chevron
/// header reveals the three labeled inputs; blank fields fall back to globals.
#[component]
pub fn ModelRowEditor(
    model_key: String,
    concrete_id: String,
    aliases: Vec<String>,
    current: Option<ModelContextOverride>,
    global: GlobalContextConfig,
) -> Element {
    let mut model_context = use_context::<Signal<ModelContextState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut open = use_signal(|| false);
    let mut saving = use_signal(|| false);
    let mut dirty = use_signal(|| false);
    let just_saved = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);
    let mut max_input = use_signal(String::new);
    let mut threshold_input = use_signal(String::new);
    let mut retain_input = use_signal(String::new);
    // Dioxus reuses component instances on prop change — resync inputs when the
    // row identity moves or the saved override changes with no pending edits.
    let mut synced: Signal<Option<(String, Option<ModelContextOverride>)>> = use_signal(|| None);

    let max_now = max_input.read().clone();
    let threshold_now = threshold_input.read().clone();
    let retain_now = retain_input.read().clone();
    let prev = synced.read().clone();
    if should_resync(
        prev.as_ref(),
        &model_key,
        &current,
        (&max_now, &threshold_now, &retain_now),
    ) {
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

    let title = if aliases.is_empty() {
        concrete_id.clone()
    } else {
        format!("{} · {}", concrete_id, aliases.join(", "))
    };
    let has_override = current.is_some();

    let max_val = max_input.read().clone();
    let threshold_val = threshold_input.read().clone();
    let retain_val = retain_input.read().clone();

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

    let chevron = if open() { "\u{25be}" } else { "\u{25b8}" };
    let caption = format!(
        "Blank keeps the global {}-token tail",
        fmt_thousands(global.compact_tail_tokens)
    );
    let max_placeholder = fmt_thousands(global.max_tokens);
    let threshold_placeholder = fmt_thousands(global.compact_threshold);

    rsx! {
        div {
            class: "flex flex-col border-l border-gray-700 ml-1",
            div {
                class: "flex items-center gap-2 px-2 py-1.5",
                button {
                    class: "flex items-center gap-2 min-w-0 flex-1 text-left",
                    onclick: move |_| open.toggle(),
                    span { class: "text-[10px] text-mute w-2 flex-shrink-0", "{chevron}" }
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
            if open() {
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
                                onchange: on_save,
                            }
                        }
                        p { class: "text-[10px] text-gray-500 text-right", "{caption}" }
                    }
                    if let Some(ref err) = *error_msg.read() {
                        p { class: "text-xs text-red-400", "{err}" }
                    }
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
    inputs: (&str, &str, &str),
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
    let (max, threshold, retain) = inputs;
    max == opt_to_string(prev_current.as_ref().and_then(|o| o.max_tokens))
        && threshold == opt_to_string(prev_current.as_ref().and_then(|o| o.compact_threshold))
        && retain
            == opt_to_string(
                prev_current
                    .as_ref()
                    .and_then(|o| o.retain_percent.map(u64::from)),
            )
}

/// Grouped signals threaded into `save_loop` (keeps the arg list sane).
struct SaveSignals {
    max_input: Signal<String>,
    threshold_input: Signal<String>,
    retain_input: Signal<String>,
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
        // Blank-max fallback mirrors dispatch: discovered window, else global.
        let fallback_max = {
            let st = model_context.read();
            st.discovered
                .get(&model)
                .map(|d| d.max_tokens)
                .unwrap_or(st.global.max_tokens)
        };
        match parse_override_inputs(&max_s, &threshold_s, &retain_s, fallback_max) {
            Ok(ovr) => {
                let all_unset = ovr.max_tokens.is_none()
                    && ovr.compact_threshold.is_none()
                    && ovr.retain_percent.is_none();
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

/// Refetch-after-write: pulls the canonical map, decrements `pending`,
/// reports errors. Returns whether the write+refetch fully succeeded.
async fn finish_write(
    res: Result<(), String>,
    model_context: &mut Signal<ModelContextState>,
    toasts: &mut Signal<ToastState>,
) -> bool {
    match res {
        Ok(()) => match api::fetch_model_context().await {
            Ok(fresh) => {
                if let Ok(mut st) = model_context.try_write() {
                    st.overrides = fresh.overrides;
                    st.global = fresh.global;
                    st.discovered = fresh.discovered;
                    st.loaded = true;
                    if st.pending > 0 {
                        st.pending -= 1;
                    }
                }
                true
            }
            Err(e) => {
                decrement_pending(model_context);
                report_api_error(toasts, "Refetch model context", &e);
                false
            }
        },
        Err(e) => {
            decrement_pending(model_context);
            report_api_error(toasts, "Save model context", e);
            false
        }
    }
}

fn decrement_pending(model_context: &mut Signal<ModelContextState>) {
    if let Ok(mut st) = model_context.try_write() {
        if st.pending > 0 {
            st.pending -= 1;
        }
    }
}

fn flash_saved(just_saved: Signal<bool>) {
    let mut js = just_saved;
    if let Ok(mut s) = js.try_write() {
        *s = true;
    }
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::TimeoutFuture::new(1500).await;
        if let Ok(mut s) = js.try_write() {
            *s = false;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ovr(max: Option<u64>, threshold: Option<u64>, retain: Option<u8>) -> ModelContextOverride {
        ModelContextOverride {
            max_tokens: max,
            compact_threshold: threshold,
            retain_percent: retain,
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
        assert!(should_resync(None, "k", &None, ("", "", "")));
        let prev = ("old".to_string(), None);
        assert!(should_resync(Some(&prev), "new", &None, ("", "", "")));
    }

    #[test]
    fn should_resync_skips_when_override_unchanged() {
        let cur = Some(ovr(Some(1000), None, None));
        let prev = ("k".to_string(), cur.clone());
        assert!(!should_resync(Some(&prev), "k", &cur, ("1000", "", "")));
    }

    #[test]
    fn should_resync_when_override_changed_and_inputs_clean() {
        // Inputs still equal the last-synced override → safe to adopt the new one.
        let prev = ("k".to_string(), None);
        let next = Some(ovr(Some(2000), None, None));
        assert!(should_resync(Some(&prev), "k", &next, ("", "", "")));
    }

    #[test]
    fn should_resync_clears_inputs_on_reset_after_add() {
        // Add persisted an override (synced advanced to Some); Clear deletes it,
        // so current→None while inputs still hold the saved value — resync clears.
        let prev = ("k".to_string(), Some(ovr(Some(50000), None, None)));
        assert!(should_resync(Some(&prev), "k", &None, ("50000", "", "")));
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
            ("2000", "1500", "20")
        ));
    }
}
