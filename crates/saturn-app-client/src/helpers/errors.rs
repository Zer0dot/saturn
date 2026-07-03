//! Centralized API-error surfacing: posts an error toast and mirrors to
//! `console.warn`. Use for `Result<_, String>` from `net::api`; skip for
//! expected non-errors (e.g. bootstrap 401 when logged out).

use dioxus::prelude::*;

use crate::models::{ToastKind, ToastState};

/// Push an error toast `"{context}: {err}"` and mirror to `console.warn`.
/// `context` is the human-readable operation name; `err` is anything `Display`.
pub fn report_api_error<E: std::fmt::Display>(
    toasts: &mut Signal<ToastState>,
    context: &str,
    err: E,
) {
    let msg = format!("{context}: {err}");
    web_sys::console::warn_1(&msg.clone().into());
    toasts.write().push(ToastKind::Error, msg);
}
