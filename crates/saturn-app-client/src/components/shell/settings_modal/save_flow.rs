//! Optimistic-save plumbing shared by the settings sections that POST a
//! setting, then refetch the canonical value (the SSE handler skips its own
//! refetch while the section's `pending` counter is > 0). Every early return
//! MUST land in `decrement_pending` — a missed branch strands `pending` above
//! zero and permanently suppresses SSE refetch for that key.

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
