//! Centralized API-error surfacing. Replaces the prior
//! `web_sys::console::warn_1(&format!("{name} failed: {e}").into())` pattern
//! at REST-call sites. Posts an error toast AND mirrors to the console so the
//! debugging signal isn't lost.
//!
//! Use this anywhere a `Result<_, String>` from `net::api` is being inspected.
//! Don't use it for expected non-errors (e.g. 401 on bootstrap when the user
//! isn't logged in yet — those have their own flow paths).

use dioxus::prelude::*;

use crate::models::{ToastKind, ToastState};

/// Push an error toast with `"{context}: {err}"` and write the same string to
/// `console.warn`. Caller passes the `ToastState` signal (captured from
/// context). `context` is the human-readable operation name — usually the
/// `net::api` function name without the prefix, e.g. `"Load chat history"`.
/// `err` is anything that `Display`s: the `String` returned by `net::api::*`
/// helpers, an `AuthError`, or whatever other `Error` type a call surface.
pub fn report_api_error<E: std::fmt::Display>(
    toasts: &mut Signal<ToastState>,
    context: &str,
    err: E,
) {
    let msg = format!("{context}: {err}");
    web_sys::console::warn_1(&msg.clone().into());
    toasts.write().push(ToastKind::Error, msg);
}
