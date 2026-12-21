//! Save plumbing shared by the settings sections: busy/confirm helpers, the
//! saved-mark and key-entry form, and the optimistic POST-then-refetch flow
//! (the SSE handler skips its own refetch while a `pending` counter is > 0).
//! Every early return MUST land in `decrement_pending` — a missed branch
//! strands `pending` above zero and permanently suppresses SSE refetch.

use dioxus::prelude::*;
use std::future::Future;

use crate::helpers::errors::report_api_error;
use crate::models::ToastState;

/// Post-write flow: on POST success, awaits `refetch`; on refetch success runs
/// `apply` and decrements `pending`; every failure branch (POST err, refetch
/// err) reports a toast and still decrements. Returns whether the full
/// write+refetch succeeded. `ctx` is `(save_error_label, refetch_error_label)`.
/// `try_write` guards drop before each `.await`.
pub async fn finish_write<S, F, Fut>(
    res: Result<(), String>,
    state: &mut Signal<S>,
    toasts: &mut Signal<ToastState>,
    pending: impl Fn(&mut S) -> &mut u32 + Copy,
    refetch: impl FnOnce() -> Fut,
    apply: impl FnOnce(F, &mut S),
    ctx: (&str, &str),
) -> bool
where
    S: 'static,
    Fut: Future<Output = Result<F, String>>,
{
    let (save_ctx, refetch_ctx) = ctx;
    match res {
        Ok(()) => match refetch().await {
            Ok(fresh) => {
                if let Ok(mut st) = state.try_write() {
                    apply(fresh, &mut st);
                    let p = pending(&mut st);
                    if *p > 0 {
                        *p -= 1;
                    }
                }
                true
            }
            Err(e) => {
                decrement_pending(state, pending);
                report_api_error(toasts, refetch_ctx, &e);
                false
            }
        },
        Err(e) => {
            decrement_pending(state, pending);
            report_api_error(toasts, save_ctx, e);
            false
        }
    }
}

/// Guarded decrement of the `pending` counter selected by `get`.
pub fn decrement_pending<S: 'static>(state: &mut Signal<S>, get: impl Fn(&mut S) -> &mut u32) {
    if let Ok(mut st) = state.try_write() {
        let p = get(&mut st);
        if *p > 0 {
            *p -= 1;
        }
    }
}

/// Runs `task` with `busy` set; a no-op while a previous run is in flight.
pub fn spawn_busy(mut busy: Signal<bool>, task: impl Future<Output = ()> + 'static) {
    if *busy.peek() {
        return;
    }
    busy.set(true);
    wasm_bindgen_futures::spawn_local(async move {
        task.await;
        if let Ok(mut b) = busy.try_write() {
            *b = false;
        }
    });
}

/// Blocking `window.confirm`; false when the window is unavailable.
pub fn confirm(msg: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.confirm_with_message(msg).ok())
        .unwrap_or(false)
}

/// Set `just_saved`, then clear it after 1.5s so the "✓ Saved" flash fades.
pub fn flash_saved(just_saved: Signal<bool>) {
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

/// Fixed-width spinner/check slot shown beside a saving control.
#[component]
pub fn SaveMark(saving: bool, just_saved: bool) -> Element {
    rsx! {
        span {
            class: "w-4 text-center text-xs flex-shrink-0",
            if saving {
                span { class: "inline-block animate-spin text-mute", title: "Saving…", "⟳" }
            } else if just_saved {
                span { class: "text-gold", title: "Saved", "✓" }
            }
        }
    }
}

/// Mount-local state of one API-key entry form.
#[derive(Clone, Copy, PartialEq)]
pub struct KeyDraft {
    pub value: Signal<String>,
    pub saving: Signal<bool>,
    pub error: Signal<Option<String>>,
}

pub fn use_key_draft() -> KeyDraft {
    KeyDraft {
        value: use_signal(String::new),
        saving: use_signal(|| false),
        error: use_signal(|| None),
    }
}

impl KeyDraft {
    pub fn clear_value(mut self) {
        if let Ok(mut v) = self.value.try_write() {
            v.clear();
        }
    }

    /// Shows `msg` inline; false when the form has already unmounted.
    pub fn show_error(mut self, msg: String) -> bool {
        match self.error.try_write() {
            Ok(mut e) => {
                *e = Some(msg);
                true
            }
            Err(_) => false,
        }
    }

    pub fn done(mut self) {
        if let Ok(mut s) = self.saving.try_write() {
            *s = false;
        }
    }
}

/// Password field + Save. `on_submit` gets the trimmed key once `saving` is
/// set; the owner clears `saving` via [`KeyDraft::done`].
#[component]
pub fn KeyForm(draft: KeyDraft, placeholder: String, on_submit: EventHandler<String>) -> Element {
    let KeyDraft {
        mut value,
        mut saving,
        mut error,
    } = draft;
    let mut submit = move || {
        if saving() {
            return;
        }
        let key = value.read().trim().to_string();
        if key.is_empty() {
            error.set(Some("Paste a key first.".into()));
            return;
        }
        saving.set(true);
        error.set(None);
        on_submit.call(key);
    };

    rsx! {
        div {
            class: "flex gap-2",
            input {
                r#type: "password",
                autocomplete: "off",
                spellcheck: "false",
                placeholder,
                class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                value: "{value.read()}",
                oninput: move |evt| value.set(evt.value()),
                onkeydown: move |evt: KeyboardEvent| {
                    if evt.key() == Key::Enter {
                        evt.prevent_default();
                        submit();
                    }
                },
            }
            button {
                class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50 flex-shrink-0",
                class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                disabled: saving(),
                onclick: move |_| submit(),
                if saving() { "Saving…" } else { "Save" }
            }
        }
        if let Some(ref err) = *error.read() {
            p { class: "text-xs text-red-400", "{err}" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::Cell;

    thread_local! {
        static DRAFT: Cell<Option<KeyDraft>> = const { Cell::new(None) };
    }

    fn key_form_root() -> Element {
        let draft = use_key_draft();
        DRAFT.with(|d| d.set(Some(draft)));
        rsx! {
            KeyForm { draft, placeholder: "sk-…", on_submit: |_| {} }
        }
    }

    #[test]
    fn key_form_shows_errors_inline_and_reports_a_gone_form() {
        let mut dom = VirtualDom::new(key_form_root);
        dom.rebuild_in_place();
        let draft = DRAFT.with(Cell::get).unwrap();
        assert!(dom.in_runtime(|| draft.show_error("Bad key".into())));
        dom.render_immediate(&mut NoOpMutations);
        assert!(dioxus_ssr::render(&dom).contains("Bad key"));
        drop(dom);
        assert!(!draft.show_error("late".into()));
    }
}
