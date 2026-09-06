//! ChatGPT (Codex) sign-in wiring — self-host only. No UI of its own: the
//! add-provider catalog offers the sign-in, and once connected the managed
//! provider row in the list carries Disconnect like any other provider.

use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{CodexStatus, ToastKind, ToastState};
use crate::net::api;

/// How often the pending-login poll re-checks; the callback lands out-of-band
/// on another port, so there is no response to await.
const POLL_MS: u32 = 2000;
/// Give up polling well before the runtime drops the pending login (10 min).
const POLL_LIMIT: u32 = 240;

/// Sign-in status, refetched on every `reload` tick. `None` means the runtime
/// does not expose the routes at all — the hosted build, where the catalog
/// must not offer a per-user subscription login.
///
/// The signal is app-wide context, not mount-local: a `codex.auth_invalidated`
/// SSE event (background token refresh rejected) writes to it while Settings
/// is mounted, failing the view closed instead of leaving a stale "connected"
/// whose Refresh button 409s on click.
pub fn use_codex_status(reload: Signal<u32>) -> Signal<Option<CodexStatus>> {
    let mut status = use_context::<Signal<Option<CodexStatus>>>();
    let mut revision = use_context::<Signal<crate::models::CodexStatusRequestRevision>>();
    use_effect(move || {
        let _ = reload();
        let ticket = revision.write().begin();
        wasm_bindgen_futures::spawn_local(async move {
            // An error (or a missing route) reads as "not available"; the
            // catalog simply omits the entry. Only the newest request writes:
            // an older pre-invalidation response must not reopen Refresh.
            if let Ok(s) = api::fetch_codex_status().await {
                let current = revision
                    .try_read()
                    .map(|r| r.is_current(ticket))
                    .unwrap_or(false);
                if current {
                    if let Ok(mut w) = status.try_write() {
                        *w = s;
                    }
                }
            }
        });
    });
    status
}

/// Open the consent tab, then poll until the out-of-band callback lands.
///
/// Every post-`.await` touch of a signal goes through `try_write`: closing
/// Settings mid-flight drops the scope while these futures are still
/// scheduled, and a hard write would panic.
pub fn start_sign_in(
    status: Signal<Option<CodexStatus>>,
    status_revision: Signal<crate::models::CodexStatusRequestRevision>,
    mut waiting: Signal<bool>,
    reload: Signal<u32>,
    mut toasts: Signal<ToastState>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        match api::start_codex_login().await {
            Ok(url) => {
                // The login is parked on the runtime whether or not the tab
                // opened, so the paste box must be offered either way.
                let _ = waiting.try_write().map(|mut w| *w = true);
                open_consent_tab(&url, &mut toasts);
                match poll_until_connected(status, status_revision, waiting, reload).await {
                    PollOutcome::TimedOut => toasts.write().push(
                        ToastKind::Error,
                        "ChatGPT sign-in timed out. Try again.".to_string(),
                    ),
                    PollOutcome::Ended => toasts.write().push(
                        ToastKind::Error,
                        "ChatGPT sign-in didn't complete. Start it again.".to_string(),
                    ),
                    PollOutcome::Connected | PollOutcome::Abandoned => {}
                }
            }
            Err(e) => report_api_error(&mut toasts, "Start ChatGPT sign-in", &e),
        }
    });
}

/// The redirect landed on the browser's machine, not Saturn's: the user pastes
/// the address that tab ended up on and the runtime finishes the exchange.
/// Clearing `waiting` retires the status poll without a timeout toast.
pub fn complete_sign_in(
    redirect_url: String,
    mut redirect: Signal<String>,
    mut waiting: Signal<bool>,
    mut reload: Signal<u32>,
    mut toasts: Signal<ToastState>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        match api::complete_codex_login(&redirect_url).await {
            Ok(()) => {
                let _ = redirect.try_write().map(|mut r| r.clear());
                let _ = waiting.try_write().map(|mut w| *w = false);
                let _ = reload.try_write().map(|mut r| *r += 1);
            }
            Err(e) => report_api_error(&mut toasts, "Complete ChatGPT sign-in", &e),
        }
    });
}

pub fn refresh_models(
    mut running: Signal<bool>,
    mut reload: Signal<u32>,
    mut toasts: Signal<ToastState>,
) {
    if running() {
        return;
    }
    running.set(true);
    wasm_bindgen_futures::spawn_local(async move {
        match api::refresh_codex_models().await {
            Ok(result) => {
                toasts.write().push(
                    if result.changed {
                        ToastKind::Success
                    } else {
                        ToastKind::Info
                    },
                    refresh_summary(result.changed, result.count),
                );
                let _ = reload.try_write().map(|mut value| *value += 1);
            }
            Err(error) => report_api_error(&mut toasts, "Refresh Codex models", &error),
        }
        let _ = running.try_write().map(|mut value| *value = false);
    });
}

fn refresh_summary(changed: bool, count: usize) -> String {
    if changed {
        format!("Codex model list refreshed ({count} available)")
    } else {
        format!("Codex models already up to date ({count} available)")
    }
}

pub fn disconnect(mut reload: Signal<u32>, mut toasts: Signal<ToastState>) {
    wasm_bindgen_futures::spawn_local(async move {
        match api::logout_codex().await {
            Ok(()) => {
                let _ = reload.try_write().map(|mut r| *r += 1);
            }
            Err(e) => report_api_error(&mut toasts, "Disconnect ChatGPT", &e),
        }
    });
}

/// Popups are blocked unless the click is still the current user gesture, so
/// this must run before any `.await`. Falls back to a copyable toast.
fn open_consent_tab(url: &str, toasts: &mut Signal<ToastState>) -> bool {
    let opened = web_sys::window().and_then(|w| w.open_with_url_and_target(url, "_blank").ok());
    if opened.flatten().is_none() {
        toasts.write().push(
            ToastKind::Error,
            format!("Popup blocked — open this to finish signing in: {url}"),
        );
        return false;
    }
    true
}

async fn poll_until_connected(
    mut status: Signal<Option<CodexStatus>>,
    mut status_revision: Signal<crate::models::CodexStatusRequestRevision>,
    mut waiting: Signal<bool>,
    mut reload: Signal<u32>,
) -> PollOutcome {
    for _ in 0..POLL_LIMIT {
        gloo_timers::future::TimeoutFuture::new(POLL_MS).await;
        if waiting.try_read().map(|w| !*w).unwrap_or(true) {
            return PollOutcome::Abandoned;
        }
        let ticket = status_revision.write().begin();
        if let Ok(Some(s)) = api::fetch_codex_status().await {
            // An invalidation/reconnect/reload that began after this poll read
            // wins. Never let the older healthy response reopen Refresh.
            let current = status_revision
                .try_read()
                .map(|r| r.is_current(ticket))
                .unwrap_or(false);
            if !current {
                continue;
            }
            match poll_verdict(&s) {
                Verdict::Connected => {
                    if status.try_write().map(|mut w| *w = Some(s)).is_err() {
                        return PollOutcome::Abandoned;
                    }
                    let _ = waiting.try_write().map(|mut w| *w = false);
                    let _ = reload.try_write().map(|mut r| *r += 1);
                    return PollOutcome::Connected;
                }
                Verdict::Ended => {
                    let _ = waiting.try_write().map(|mut w| *w = false);
                    return PollOutcome::Ended;
                }
                Verdict::Keep => {}
            }
        }
    }
    let _ = waiting.try_write().map(|mut w| *w = false);
    PollOutcome::TimedOut
}

/// Whether the credential the user is waiting on has landed. A re-login
/// starts out already connected, so the expired flag clearing — not
/// `connected` — is what says the new one arrived.
fn login_landed(s: &CodexStatus) -> bool {
    s.connected && !s.needs_relogin
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Connected,
    /// The runtime no longer holds the login and nothing landed: it was
    /// declined, went stale, or the exchange failed. Polling on is pointless.
    Ended,
    Keep,
}

fn poll_verdict(s: &CodexStatus) -> Verdict {
    if login_landed(s) {
        Verdict::Connected
    } else if !s.pending_login {
        Verdict::Ended
    } else {
        Verdict::Keep
    }
}

/// Why the poll stopped; `TimedOut` and `Ended` owe the user an explanation.
enum PollOutcome {
    Connected,
    TimedOut,
    Ended,
    Abandoned,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(connected: bool, needs_relogin: bool) -> CodexStatus {
        CodexStatus {
            connected,
            needs_relogin,
            ..Default::default()
        }
    }

    fn pending(connected: bool, needs_relogin: bool) -> CodexStatus {
        CodexStatus {
            pending_login: true,
            ..status(connected, needs_relogin)
        }
    }

    /// A poll keeps waiting only while the runtime still holds the login;
    /// a dropped login (declined, stale, failed exchange) ends it without
    /// burning the full timeout.
    #[test]
    fn poll_stops_when_the_runtime_drops_the_login() {
        assert_eq!(poll_verdict(&pending(false, false)), Verdict::Keep);
        assert_eq!(poll_verdict(&status(false, false)), Verdict::Ended);
        assert_eq!(poll_verdict(&status(true, false)), Verdict::Connected);
        // Re-login: still connected on the old credential while it waits.
        assert_eq!(poll_verdict(&pending(true, true)), Verdict::Keep);
        assert_eq!(poll_verdict(&status(true, true)), Verdict::Ended);
    }

    #[test]
    fn refresh_summary_distinguishes_change_from_no_op() {
        assert_eq!(
            refresh_summary(true, 3),
            "Codex model list refreshed (3 available)"
        );
        assert_eq!(
            refresh_summary(false, 3),
            "Codex models already up to date (3 available)"
        );
    }

    #[test]
    fn a_re_login_is_not_done_until_the_expired_flag_clears() {
        assert!(login_landed(&status(true, false)));
        assert!(!login_landed(&status(true, true)));
        assert!(!login_landed(&status(false, false)));
    }
}
