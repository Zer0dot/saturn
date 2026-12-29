//! ChatGPT (Codex) sign-in wiring — self-host only. No UI of its own: the
//! add-provider catalog offers the sign-in, and once connected the managed
//! provider row in the list carries Disconnect like any other provider.

use std::future::Future;

use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;

use super::save_flow::spawn_busy;
use crate::helpers::errors::report_api_error;
use crate::helpers::hooks::set_if_mounted;
use crate::models::{CodexStatus, SignInOutcome, ToastKind, ToastState};
use crate::net::api;

/// How often a sign-in in progress is re-checked: its redirect lands on
/// another port, so neither a response nor an event announces the end.
const POLL_MS: u32 = 2_000;
/// The longest wait between reads while they bring nothing.
const MAX_POLL_MS: u32 = 30_000;

/// Sign-in status, refetched on every `reload` tick. `None` means the runtime
/// does not expose the routes, so the catalog must not offer the sign-in.
///
/// The signal is app-wide context, not mount-local: a `codex.auth_invalidated`
/// SSE event (background token refresh rejected) writes to it while Settings
/// is mounted, failing the view closed instead of leaving a stale "connected"
/// whose Refresh button 409s on click.
pub fn use_codex_status(reload: Signal<u32>) -> Signal<Option<CodexStatus>> {
    let status = use_context::<Signal<Option<CodexStatus>>>();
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
                    set_if_mounted(status, s);
                }
            }
        });
    });
    status
}

/// Follows the sign-in while `waiting`, which a login that the runtime already
/// holds when Settings opens sets, too. Unmounting ends it without a word.
fn use_waiting_sign_in<P, S>(
    status: Signal<Option<CodexStatus>>,
    waiting: Signal<bool>,
    pause: impl Fn(u32) -> P + Copy + 'static,
    read: impl Fn() -> S + Copy + 'static,
    ended: impl FnMut(CodexStatus) + Copy + 'static,
) where
    P: Future<Output = ()> + 'static,
    S: Future<Output = Option<CodexStatus>> + 'static,
{
    use_effect(move || {
        if status.read().as_ref().is_some_and(|s| s.pending_login) {
            set_if_mounted(waiting, true);
        }
    });
    use_sign_in_poll(move || *waiting.read(), pause, read, ended);
}

/// Opens the consent tab and starts waiting for the out-of-band callback.
///
/// Every post-`.await` touch of a signal goes through `try_write`: closing
/// Settings mid-flight drops the scope while these futures are still
/// scheduled, and a hard write would panic.
pub fn start_sign_in(waiting: Signal<bool>, mut toasts: Signal<ToastState>) {
    wasm_bindgen_futures::spawn_local(async move {
        let started = api::start_codex_login().await;
        let started = wait_for_consent(started, waiting, |url| open_consent_tab(url, &mut toasts));
        if let Err(e) = started {
            report_api_error(&mut toasts, "Start ChatGPT sign-in", &e);
        }
    });
}

/// The login is parked on the runtime whether or not its tab opens, so the
/// paste box is offered either way.
fn wait_for_consent(
    started: Result<String, String>,
    waiting: Signal<bool>,
    open: impl FnOnce(&str),
) -> Result<(), String> {
    open(&started?);
    set_if_mounted(waiting, true);
    Ok(())
}

/// The redirect landed on the browser's machine, not Saturn's: the user pastes
/// the address that tab ended up on and the runtime finishes the exchange.
/// Clearing `waiting` retires the status poll without a toast.
pub fn complete_sign_in(
    redirect_url: String,
    mut redirect: Signal<String>,
    waiting: Signal<bool>,
    mut reload: Signal<u32>,
    mut toasts: Signal<ToastState>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        match api::complete_codex_login(&redirect_url).await {
            Ok(()) => {
                let _ = redirect.try_write().map(|mut r| r.clear());
                set_if_mounted(waiting, false);
                let _ = reload.try_write().map(|mut r| *r += 1);
            }
            Err(e) => report_api_error(&mut toasts, "Complete ChatGPT sign-in", &e),
        }
    });
}

pub fn refresh_models(
    running: Signal<bool>,
    mut reload: Signal<u32>,
    mut toasts: Signal<ToastState>,
) {
    spawn_busy(running, async move {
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

/// Falls back to a copyable toast when the browser blocks the popup.
fn open_consent_tab(url: &str, toasts: &mut Signal<ToastState>) {
    let opened = web_sys::window().and_then(|w| w.open_with_url_and_target(url, "_blank").ok());
    if opened.flatten().is_none() {
        toasts.write().push(
            ToastKind::Error,
            format!("Popup blocked — open this to finish signing in: {url}"),
        );
    }
}

/// Follows the sign-in of this section until it ends or `waiting` is cleared.
pub fn use_followed_sign_in(
    status: Signal<Option<CodexStatus>>,
    status_revision: Signal<crate::models::CodexStatusRequestRevision>,
    waiting: Signal<bool>,
    reload: Signal<u32>,
    toasts: Signal<ToastState>,
) {
    let read = move || async move {
        let mut revision = status_revision;
        let ticket = revision.write().begin();
        let fresh = read_status().await;
        // An invalidation, reconnect or reload that began after this read
        // wins: an older healthy response must not reopen Refresh.
        fresh.filter(|_| revision.try_peek().is_ok_and(|r| r.is_current(ticket)))
    };
    let ended = move |fresh: CodexStatus| {
        let (mut status, mut reload, mut toasts) = (status, reload, toasts);
        let (kind, message) = match sign_in_outcome(Some(&fresh)) {
            Ok(note) => (ToastKind::Info, note),
            Err(error) => (ToastKind::Error, error),
        };
        toasts.write().push(kind, message.to_string());
        status.set(Some(fresh));
        set_if_mounted(waiting, false);
        let _ = reload.try_write().map(|mut r| *r += 1);
    };
    use_waiting_sign_in(status, waiting, poll_pause, read, ended);
}

/// `None` when the runtime gave no answer.
pub async fn read_status() -> Option<CodexStatus> {
    api::fetch_codex_status().await.ok().flatten()
}

pub fn poll_pause(ms: u32) -> TimeoutFuture {
    TimeoutFuture::new(ms)
}

/// What follows a read of the status of a sign-in.
#[derive(Debug, PartialEq)]
enum Next {
    Poll,
    /// The runtime no longer holds the login: say how it ended.
    Close(CodexStatus),
    /// Nobody waits for it any more.
    Stop,
}

/// The polls of one sign-in.
#[derive(Default)]
struct Polls {
    /// Reads in a row that failed, or whose end the caller could not act on.
    misses: u32,
}

impl Polls {
    fn pause_ms(&self) -> u32 {
        MAX_POLL_MS.min(POLL_MS << self.misses.min(4))
    }

    fn next(&mut self, wanted: bool, read: Option<CodexStatus>) -> Next {
        match read {
            _ if !wanted => Next::Stop,
            Some(status) if status.pending_login => {
                self.misses = 0;
                Next::Poll
            }
            ended => {
                self.misses += 1;
                ended.map_or(Next::Poll, Next::Close)
            }
        }
    }
}

/// Polls a sign-in from the time it is `wanted` until it is not; `ended` gets
/// each status in which the runtime no longer holds it, and ends the wait. The
/// runtime drops one after 10 minutes.
pub fn use_sign_in_poll<P, S>(
    wanted: impl FnMut() -> bool + 'static,
    pause: impl Fn(u32) -> P + Copy + 'static,
    read: impl Fn() -> S + Copy + 'static,
    ended: impl FnMut(CodexStatus) + Copy + 'static,
) where
    P: Future<Output = ()> + 'static,
    S: Future<Output = Option<CodexStatus>> + 'static,
{
    let wanted = use_memo(wanted);
    use_resource(move || {
        let is_wanted = wanted();
        async move {
            if is_wanted {
                poll_login(move || *wanted.read(), pause, read, ended).await;
            }
        }
    });
}

async fn poll_login<P, S>(
    wanted: impl Fn() -> bool,
    pause: impl Fn(u32) -> P,
    read: impl Fn() -> S,
    mut ended: impl FnMut(CodexStatus),
) where
    P: Future<Output = ()>,
    S: Future<Output = Option<CodexStatus>>,
{
    let mut polls = Polls::default();
    while wanted() {
        pause(polls.pause_ms()).await;
        // Not even a read: it would outrank the reload that ended the wait.
        if !wanted() {
            return;
        }
        let status = read().await;
        match polls.next(wanted(), status) {
            Next::Poll => {}
            Next::Close(status) => ended(status),
            Next::Stop => return,
        }
    }
}

/// A usable credential.
pub fn healthy(s: &CodexStatus) -> bool {
    s.connected && !s.needs_relogin
}

/// What to say once a sign-in ended. An earlier credential can still work
/// after one that did not; without an outcome the text must hold for both.
pub fn sign_in_outcome(now: Option<&CodexStatus>) -> Result<&'static str, &'static str> {
    use SignInOutcome::*;
    let ended = now.and_then(|status| status.last_sign_in);
    match (now.is_some_and(healthy), ended) {
        (true, Some(Succeeded)) => Ok("ChatGPT is connected."),
        (true, None) => Ok("Sign-in ended. ChatGPT is connected."),
        (true, Some(Declined)) => {
            Err("OpenAI declined the new sign-in. Your earlier ChatGPT sign-in still works.")
        }
        (true, Some(Failed)) => {
            Err("The new sign-in failed. Your earlier ChatGPT sign-in still works.")
        }
        (false, Some(Declined)) => Err("OpenAI declined the sign-in. Start it again."),
        (false, _) => Err("ChatGPT sign-in didn't complete. Start it again."),
    }
}

/// A clock and a runtime for a component that follows a sign-in.
#[cfg(test)]
pub(crate) mod desk {
    use super::CodexStatus;
    use dioxus::dioxus_core::NoOpMutations;
    use dioxus::prelude::VirtualDom;
    use std::cell::RefCell;
    use std::future::{poll_fn, ready, Future};
    use std::task::{Poll, Waker};

    #[derive(Default)]
    struct Seen {
        pauses: Vec<u32>,
        is_due: bool,
        waker: Option<Waker>,
        reply: Option<CodexStatus>,
        reads: u32,
        ends: u32,
    }

    thread_local! {
        static SEEN: RefCell<Seen> = RefCell::default();
    }

    pub(crate) fn pause(ms: u32) -> impl Future<Output = ()> {
        SEEN.with_borrow_mut(|seen| seen.pauses.push(ms));
        poll_fn(|cx| {
            SEEN.with_borrow_mut(|seen| match std::mem::take(&mut seen.is_due) {
                true => Poll::Ready(()),
                false => {
                    seen.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
        })
    }

    pub(crate) fn read() -> impl Future<Output = Option<CodexStatus>> {
        ready(SEEN.with_borrow_mut(|seen| {
            seen.reads += 1;
            seen.reply.take()
        }))
    }

    pub(crate) fn ended(_: &CodexStatus) {
        SEEN.with_borrow_mut(|seen| seen.ends += 1);
    }

    pub(crate) fn pending() -> Option<CodexStatus> {
        Some(CodexStatus {
            pending_login: true,
            connected: true,
            ..Default::default()
        })
    }

    pub(crate) struct Desk(VirtualDom);

    impl Desk {
        pub(crate) fn new(mut dom: VirtualDom) -> Self {
            SEEN.take();
            dom.rebuild_in_place();
            let mut desk = Self(dom);
            desk.settle();
            desk
        }

        fn settle(&mut self) {
            for _ in 0..8 {
                self.0.render_immediate(&mut NoOpMutations);
            }
        }

        pub(crate) fn run<T>(&mut self, act: impl FnOnce() -> T) -> T {
            let done = self.0.in_runtime(act);
            self.settle();
            done
        }

        /// Ends the pause, if one is awaited; a read then gets `reply`.
        pub(crate) fn tick(&mut self, reply: Option<CodexStatus>) {
            let waker = SEEN.with_borrow_mut(|seen| {
                (seen.is_due, seen.reply) = (true, reply);
                seen.waker.take()
            });
            if let Some(waker) = waker {
                waker.wake();
            }
            self.settle();
            SEEN.with_borrow_mut(|seen| seen.is_due = false);
        }

        /// The length of each pause so far.
        pub(crate) fn pauses(&self) -> Vec<u32> {
            SEEN.with_borrow(|seen| seen.pauses.clone())
        }

        pub(crate) fn reads(&self) -> u32 {
            SEEN.with_borrow(|seen| seen.reads)
        }

        pub(crate) fn ends(&self) -> u32 {
            SEEN.with_borrow(|seen| seen.ends)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::desk::{pending, Desk};
    use super::*;
    use std::cell::Cell;

    fn status(connected: bool, needs_relogin: bool) -> CodexStatus {
        CodexStatus {
            connected,
            needs_relogin,
            ..Default::default()
        }
    }

    #[test]
    fn each_read_decides_what_follows() {
        let done = status(true, false);
        let ended = |last_sign_in| CodexStatus {
            last_sign_in: Some(last_sign_in),
            ..done.clone()
        };
        let mut polls = Polls::default();
        for (wanted, read, next, pause_ms) in [
            (true, pending(), Next::Poll, 2_000),
            (true, None, Next::Poll, 4_000),
            (true, None, Next::Poll, 8_000),
            (true, None, Next::Poll, 16_000),
            (true, None, Next::Poll, 30_000),
            (true, None, Next::Poll, 30_000),
            (true, pending(), Next::Poll, 2_000),
            (true, Some(done.clone()), Next::Close(done.clone()), 4_000),
            // The caller could not act on that end, so it is offered again.
            (true, Some(done.clone()), Next::Close(done.clone()), 8_000),
        ] {
            assert_eq!(polls.next(wanted, read), next);
            assert_eq!(polls.pause_ms(), pause_ms, "{next:?}");
        }
        use SignInOutcome::*;
        for outcome in [Succeeded, Declined, Failed] {
            let read = ended(outcome);
            assert_eq!(polls.next(true, Some(read.clone())), Next::Close(read));
        }
        for read in [pending(), None, Some(done)] {
            assert_eq!(polls.next(false, read), Next::Stop);
        }
        polls.misses = u32::MAX;
        assert_eq!(polls.pause_ms(), 30_000);
    }

    thread_local! {
        static SIGNALS: Cell<Option<Signals>> = const { Cell::new(None) };
    }
    type Signals = (Signal<Option<CodexStatus>>, Signal<bool>);

    /// A section that takes an end as [`use_followed_sign_in`] does.
    #[component]
    fn Waiting(parked: bool) -> Element {
        let status = use_signal(|| pending().filter(|_| parked));
        let waiting = use_signal(|| false);
        SIGNALS.set(Some((status, waiting)));
        use_waiting_sign_in(status, waiting, desk::pause, desk::read, move |fresh| {
            let (mut status, mut waiting) = (status, waiting);
            desk::ended(&fresh);
            status.set(Some(fresh));
            waiting.set(false);
        });
        rsx! {}
    }

    #[test]
    fn a_sign_in_is_followed_from_its_start_until_the_redirect_ends_it() {
        for parked in [true, false] {
            let dom = VirtualDom::new_with_props(Waiting, WaitingProps { parked });
            let mut desk = Desk::new(dom);
            let (_, waiting) = SIGNALS.get().unwrap();
            if !parked {
                assert!(desk.pauses().is_empty(), "nothing to follow");
                let refused = Err("busy".to_string());
                desk.run(|| assert!(wait_for_consent(refused, waiting, |_| panic!()).is_err()));
                assert!(desk.pauses().is_empty());
                let opened = Cell::new(false);
                let open = |url: &str| opened.set(url == "https://auth.example");
                let url = Ok("https://auth.example".to_string());
                desk.run(|| wait_for_consent(url, waiting, open).unwrap());
                assert!(opened.get());
            }
            assert!(desk.run(|| *waiting.peek()), "the paste box is offered");
            assert_eq!(desk.pauses(), [2_000]);
            desk.tick(pending());
            desk.tick(None);
            assert_eq!(desk.pauses(), [2_000, 2_000, 4_000]);
            assert_eq!(desk.ends(), 0);

            desk.tick(Some(status(true, false)));
            assert_eq!(desk.ends(), 1);
            assert!(!desk.run(|| *waiting.peek()));
            assert_eq!(desk.pauses().len(), 3, "it polls no more");
        }
    }

    #[test]
    fn a_wait_that_is_cleared_reads_and_reports_nothing_more() {
        let props = WaitingProps { parked: true };
        let mut desk = Desk::new(VirtualDom::new_with_props(Waiting, props));
        let (mut status, mut waiting) = SIGNALS.get().unwrap();
        desk.run(|| waiting.set(false));
        desk.tick(Some(self::status(true, false)));
        assert_eq!((desk.reads(), desk.ends()), (0, 0));

        // Another login follows.
        desk.run(|| status.set(None));
        desk.run(|| status.set(pending()));
        desk.tick(Some(self::status(false, false)));
        assert_eq!((desk.reads(), desk.ends()), (1, 1));
    }

    #[test]
    fn an_ended_sign_in_reports_connected_only_over_a_usable_credential() {
        for now in [None, Some(status(false, false)), Some(status(true, true))] {
            assert!(sign_in_outcome(now.as_ref()).is_err(), "{now:?}");
        }
        assert_eq!(
            sign_in_outcome(Some(&status(true, false))),
            Ok("Sign-in ended. ChatGPT is connected.")
        );
    }

    #[test]
    fn a_re_sign_in_that_did_not_succeed_says_so_over_a_working_credential() {
        for (last_sign_in, start) in [
            ("succeeded", Ok("ChatGPT is connected.")),
            ("declined", Err("OpenAI declined the new sign-in.")),
            ("failed", Err("The new sign-in failed.")),
        ] {
            let body = serde_json::json!({"connected": true, "last_sign_in": last_sign_in});
            let status: CodexStatus = serde_json::from_value(body).unwrap();
            let outcome = sign_in_outcome(Some(&status));
            assert_eq!(outcome.is_ok(), start.is_ok(), "{last_sign_in}");
            let (Ok(text) | Err(text)) = outcome;
            let (Ok(start) | Err(start)) = start;
            assert!(text.starts_with(start), "{last_sign_in}: {text}");
        }
        let declined = CodexStatus {
            last_sign_in: Some(SignInOutcome::Declined),
            ..status(false, false)
        };
        let told = sign_in_outcome(Some(&declined));
        assert_eq!(told, Err("OpenAI declined the sign-in. Start it again."));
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

    // Also gates the catalog: an expired credential reopens sign-in.
    #[test]
    fn a_re_login_is_not_done_until_the_expired_flag_clears() {
        assert!(healthy(&status(true, false)));
        assert!(!healthy(&status(true, true)));
        assert!(!healthy(&status(false, false)));
    }
}
