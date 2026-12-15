//! The single notification path for every UI. Shared toast deadlines stay at
//! the root; the visible top-right stack follows native dialogs. Every notice
//! expires after `VISIBLE_MS` and offers the same close X for early dismissal.

use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

use crate::models::{Toast, ToastKind, ToastState};
use saturn_app_client::ui::DialogNotificationHost;

/// How long a toast stays fully visible before the fade-out begins.
const VISIBLE_MS: f64 = 5000.0;
/// Fade-out duration; must match the `duration-300` transition on the toast.
const FADE_MS: f64 = 300.0;
/// Top-right, below the 65px production header (and the legacy toolbar), so
/// the stack never covers the avatar/name or header actions.
const STACK_CLASS: &str =
    "fixed right-4 z-[10001] flex flex-col gap-2 items-end pointer-events-none";
const STACK_STYLE: &str = "top: 4.5rem; right: 1rem;";
/// `STACK_STYLE`'s top, in rem.
#[cfg(target_arch = "wasm32")]
const STACK_TOP_REM: f64 = 4.5;
/// Space kept between a dialog's header and a stack moved clear of it.
#[cfg(any(target_arch = "wasm32", test))]
const HEADER_GAP: f64 = 8.0;

/// A rectangle in viewport pixels.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    top: f64,
    bottom: f64,
    left: f64,
    right: f64,
}

/// Where a dialog-hosted stack starts. It keeps the root offset unless that
/// would cover the dialog's header; then it sits just above the header when
/// the whole stack fits there (outside the dialog, covering none of it), else
/// just under it.
#[cfg(any(target_arch = "wasm32", test))]
fn dialog_stack_top(root_top: f64, stack: Area, header: Option<Area>) -> f64 {
    let height = stack.bottom - stack.top;
    let header = header.filter(|h| h.bottom > h.top && h.right > h.left);
    let Some(header) = header.filter(|_| height > 0.0) else {
        return root_top;
    };
    let covers = root_top < header.bottom
        && root_top + height > header.top
        && stack.left < header.right
        && stack.right > header.left;
    if !covers {
        return root_top;
    }
    let above = header.top - HEADER_GAP - height;
    if above >= 0.0 {
        above
    } else {
        header.bottom + HEADER_GAP
    }
}

#[derive(Clone, Copy)]
struct ToastRoute(CopyValue<Option<Callback<String, bool>>>);

// The stack lives outside both shells, including when hosted inside a dialog.
pub fn use_toast_route(navigate: Callback<String, bool>) {
    let ToastRoute(mut route) = use_context();
    use_hook(move || route.set(Some(navigate)));
    use_drop(move || {
        if let Ok(mut slot) = route.try_write() {
            *slot = None;
        }
    });
}

pub fn use_dialog_notification_host() {
    use_context_provider(|| ToastRoute(CopyValue::new(None)));
    let mut toasts = use_context::<Signal<ToastState>>();
    let opened = use_callback(move |token| toasts.write().open_dialog_host(token));
    let closed = use_callback(move |token: String| toasts.write().close_dialog_host(&token));
    let viewport = use_callback(move |token| rsx! { ToastViewport { host: Some(token) } });
    use_context_provider(|| DialogNotificationHost {
        opened,
        closed,
        viewport,
    });
}

fn later(delay_ms: i32, action: impl FnOnce() + 'static) {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(win) = web_sys::window() else { return };
        let callback = wasm_bindgen::closure::Closure::once(action);
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            delay_ms,
        );
        callback.forget();
    }
    #[cfg(all(not(target_arch = "wasm32"), test))]
    tests::schedule(delay_ms, Box::new(action));
    #[cfg(all(not(target_arch = "wasm32"), not(test)))]
    let _ = (delay_ms, action);
}

/// Early dismissal shares the expiry path: fade, then remove this exact id.
fn dismiss(mut toasts: Signal<ToastState>, toast_id: u64) {
    if !toasts.write().begin_exit(toast_id) {
        return;
    }
    later(FADE_MS as i32, move || {
        if let Ok(mut state) = toasts.try_write() {
            state.remove(toast_id);
        }
    });
}

#[component]
pub fn Toasts() -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let ids: Vec<u64> = toasts.read().toasts.iter().map(|toast| toast.id).collect();
    rsx! {
        for id in ids { ToastLifecycle { id, key: "{id}" } }
        ToastViewport {}
    }
}

#[component]
fn ToastLifecycle(id: u64) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    // This keyed owner never moves into a dialog: switching viewports cannot restart it.
    use_hook(move || {
        #[cfg(test)]
        tests::mounted(id);
        later(VISIBLE_MS as i32, move || {
            if let Ok(mut state) = toasts.try_write() {
                state.begin_exit(id);
            }
        });
        later((VISIBLE_MS + FADE_MS) as i32, move || {
            if let Ok(mut state) = toasts.try_write() {
                state.remove(id);
            }
        });
    });
    rsx! {}
}

#[component]
fn ToastViewport(#[props(default)] host: Option<String>) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    #[cfg(target_arch = "wasm32")]
    let placement = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<DialogPlacement>)));
    let state = toasts.read();
    if state.active_dialog_host() != host.as_deref() {
        #[cfg(target_arch = "wasm32")]
        placement.borrow_mut().take();
        return rsx! {};
    }
    let list = state.toasts.clone();
    drop(state);
    let in_dialog = host.is_some();
    rsx! {
        div {
            class: STACK_CLASS,
            style: STACK_STYLE,
            aria_live: "polite",
            "data-toast-host": host.as_deref().unwrap_or("root"),
            onmounted: move |event: MountedEvent| {
                #[cfg(target_arch = "wasm32")]
                if in_dialog {
                    *placement.borrow_mut() = event
                        .downcast::<web_sys::Element>()
                        .cloned()
                        .and_then(DialogPlacement::new);
                }
                #[cfg(not(target_arch = "wasm32"))]
                let _ = (event, in_dialog);
            },
            // A fixed child can lie outside the dialog's rectangle without being a backdrop click.
            onpointerdown: move |event| event.stop_propagation(),
            onpointerup: move |event| event.stop_propagation(),
            for toast in list { ToastItem { key: "{toast.id}", toast } }
        }
    }
}

/// Keeps a dialog-hosted stack clear of its dialog's header as the stack,
/// the dialog or the window changes size.
#[cfg(target_arch = "wasm32")]
struct DialogPlacement {
    observer: web_sys::ResizeObserver,
    _resized: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
    window_resized: wasm_bindgen::closure::Closure<dyn FnMut()>,
}

#[cfg(target_arch = "wasm32")]
impl DialogPlacement {
    fn new(stack: web_sys::Element) -> Option<Self> {
        let window = web_sys::window()?;
        let dialog = stack.closest("dialog").ok()??;
        let header = dialog.query_selector(":scope > .ui-dialog-header").ok()?;
        let place = {
            let (window, stack) = (window.clone(), stack.clone());
            move || place_in_dialog(&window, &stack, header.as_ref())
        };
        place();
        let resized = wasm_bindgen::closure::Closure::new({
            let place = place.clone();
            move |_: js_sys::Array, _: web_sys::ResizeObserver| place()
        });
        let observer = web_sys::ResizeObserver::new(resized.as_ref().unchecked_ref()).ok()?;
        observer.observe(&dialog);
        observer.observe(&stack);
        let window_resized = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(place);
        let _ = window
            .add_event_listener_with_callback("resize", window_resized.as_ref().unchecked_ref());
        Some(Self {
            observer,
            _resized: resized,
            window_resized,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for DialogPlacement {
    fn drop(&mut self) {
        self.observer.disconnect();
        if let Some(window) = web_sys::window() {
            let _ = window.remove_event_listener_with_callback(
                "resize",
                self.window_resized.as_ref().unchecked_ref(),
            );
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn place_in_dialog(
    window: &web_sys::Window,
    stack: &web_sys::Element,
    header: Option<&web_sys::Element>,
) {
    // Don't force layout when a modal makes the document inert. The stack's
    // ResizeObserver will place the first toast before it is painted.
    if stack.first_element_child().is_none() {
        return;
    }
    let Some(style) = stack
        .dyn_ref::<web_sys::HtmlElement>()
        .map(|stack| stack.style())
    else {
        return;
    };
    let rem = window
        .document()
        .and_then(|document| document.document_element())
        .and_then(|root| window.get_computed_style(&root).ok().flatten())
        .and_then(|computed| computed.get_property_value("font-size").ok())
        .and_then(|size| size.trim_end_matches("px").parse::<f64>().ok())
        .unwrap_or(16.0);
    let area = |element: &web_sys::Element| {
        let rect = element.get_bounding_client_rect();
        Area {
            top: rect.top(),
            bottom: rect.bottom(),
            left: rect.left(),
            right: rect.right(),
        }
    };
    let top = dialog_stack_top(STACK_TOP_REM * rem, area(stack), header.map(area));
    let _ = style.set_property("top", &format!("{top}px"));
}

#[component]
fn ToastItem(toast: Toast) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let route = try_use_context::<ToastRoute>();
    let toast_id = toast.id;
    let exiting = toasts.read().is_exiting(toast_id);
    let (bg, border, icon) = match toast.kind {
        ToastKind::Info => ("bg-gray-800", "border-gray-600", "ℹ"),
        ToastKind::Success => ("bg-emerald-800", "border-emerald-600", "✓"),
        ToastKind::Error => ("bg-rose-900", "border-rose-600", "✕"),
    };
    rsx! {
        div {
            class: "{bg} {border} border rounded-lg shadow-xl px-4 py-3 min-w-[280px] max-w-[420px] pointer-events-auto flex items-start gap-3 animate-[slide-in_150ms_ease-out] transition-opacity duration-300 ease-out",
            class: if exiting { "opacity-0" } else { "opacity-100" },
            style: "min-width: min(280px, calc(100vw - 2rem)); max-width: min(420px, calc(100vw - 2rem));",
            "data-toast-id": toast_id.to_string(),
            if let (Some(agent_id), Some(route)) = (toast.agent_id, route) {
                button {
                    r#type: "button",
                    class: "flex items-start gap-3 flex-1 min-w-0 text-left text-sm text-gray-100 cursor-pointer hover:underline",
                    disabled: exiting,
                    onclick: move |_| {
                        let navigate = *route.0.read();
                        if navigate.is_some_and(|navigate| navigate.call(agent_id.clone())) {
                            dismiss(toasts, toast_id);
                        }
                    },
                    span { class: "font-bold flex-shrink-0", aria_hidden: "true", "{icon}" }
                    span { style: "overflow-wrap: anywhere;", "{toast.message}" }
                }
            } else {
                span { class: "text-sm font-bold flex-shrink-0", "{icon}" }
                span { class: "flex-1 text-sm text-gray-100", style: "min-width: 0; overflow-wrap: anywhere; white-space: pre-line;", "{toast.message}" }
            }
            button {
                r#type: "button",
                class: "text-gray-400 hover:text-gray-100 text-xs flex-shrink-0",
                aria_label: "Dismiss notification",
                title: "Dismiss",
                onclick: move |_| dismiss(toasts, toast_id),
                "×"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    type Timer = (i32, Box<dyn FnOnce()>);
    thread_local! {
        static STATE: Cell<Option<Signal<ToastState>>> = const { Cell::new(None) };
        static BRIDGE: Cell<Option<DialogNotificationHost>> = const { Cell::new(None) };
        static MOUNTS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
        static TIMERS: RefCell<Vec<Timer>> = RefCell::new(Vec::new());
    }
    pub(super) fn mounted(id: u64) {
        MOUNTS.with(|mounts| mounts.borrow_mut().push(id));
    }
    pub(super) fn schedule(delay_ms: i32, action: Box<dyn FnOnce()>) {
        TIMERS.with(|timers| timers.borrow_mut().push((delay_ms, action)));
    }
    fn take_timers() -> Vec<Timer> {
        TIMERS.with(|timers| std::mem::take(&mut *timers.borrow_mut()))
    }
    fn root() -> Element {
        let state = use_context_provider(|| {
            let mut state = ToastState::default();
            for id in [1, 2] {
                state.toasts.push(Toast {
                    agent_id: None,
                    id,
                    kind: ToastKind::Success,
                    message: format!("notice {id}"),
                });
            }
            Signal::new(state)
        });
        use_dialog_notification_host();
        STATE.with(|slot| slot.set(Some(state)));
        let bridge: DialogNotificationHost = consume_context();
        BRIDGE.with(|slot| slot.set(Some(bridge)));
        rsx! { Toasts {} {bridge.viewport.call("settings".into())} {bridge.viewport.call("nested".into())} }
    }
    fn html(dom: &mut VirtualDom) -> String {
        dom.render_immediate(&mut NoOpMutations);
        dioxus_ssr::render(dom)
    }

    fn stack_root() -> Element {
        let state = use_context_provider(|| Signal::new(ToastState::default()));
        use_dialog_notification_host();
        use_toast_route(use_callback(|_: String| true));
        STATE.with(|slot| slot.set(Some(state)));
        rsx! { Toasts {} }
    }

    fn area(top: f64, bottom: f64, left: f64, right: f64) -> Area {
        Area {
            top,
            bottom,
            left,
            right,
        }
    }

    #[test]
    fn a_dialog_stack_keeps_the_root_offset_unless_it_would_cover_the_header() {
        let one = area(72., 118., 1074., 1424.);
        let three = area(72., 226., 1074., 1424.);
        // Headerless (the launcher) or not yet laid out.
        assert_eq!(dialog_stack_top(72., three, None), 72.);
        assert_eq!(
            dialog_stack_top(72., three, Some(area(0., 0., 0., 0.))),
            72.
        );
        // A short centred confirm whose header lies below the stack.
        let confirm = area(418., 484., 301., 1139.);
        assert_eq!(dialog_stack_top(72., three, Some(confirm)), 72.);
        // A header beside the stack.
        assert_eq!(
            dialog_stack_top(72., three, Some(area(209., 275., 509., 931.))),
            72.
        );
        // A header that starts below the root offset's band.
        assert_eq!(
            dialog_stack_top(72., one, Some(area(13., 71., 17., 373.))),
            72.
        );
    }

    #[test]
    fn a_stack_reaching_a_short_dialogs_header_moves_above_it_else_under_it() {
        // Three notices reach a centred header with room above: outside the dialog.
        let narrow = area(72., 226., 24., 374.);
        assert_eq!(
            dialog_stack_top(72., narrow, Some(area(170., 228., 17., 373.))),
            8.
        );
        assert_eq!(
            dialog_stack_top(72., narrow, Some(area(164., 230., 17., 373.))),
            2.
        );
        // No room above a tall dialog's header: just under it.
        let settings = area(51., 117., 241., 1199.);
        assert_eq!(
            dialog_stack_top(72., area(72., 118., 1074., 1424.), Some(settings)),
            125.
        );
        assert_eq!(
            dialog_stack_top(72., narrow, Some(area(135., 193., 13., 377.))),
            201.
        );
    }

    #[test]
    fn a_moved_stack_never_meets_the_header() {
        for header_top in (0..600).step_by(7).map(f64::from) {
            for height in [46., 100., 154., 260.] {
                let header = area(header_top, header_top + 66., 300., 1140.);
                let top =
                    dialog_stack_top(72., area(72., 72. + height, 1074., 1424.), Some(header));
                assert!(
                    top + height <= header.top || top >= header.bottom,
                    "header {header_top}, stack {height}: top {top}"
                );
                assert!(top >= 0.);
            }
        }
    }

    #[test]
    fn every_notice_kind_uses_the_top_right_stack_close_x_and_expires() {
        take_timers();
        let mut dom = VirtualDom::new(stack_root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        dom.in_runtime(|| {
            let mut toasts = state.write();
            toasts.push_agent(
                ToastKind::Info,
                "Atlas is asking a question".into(),
                "a".into(),
            );
            toasts.push(ToastKind::Success, "success");
            toasts.push_agent(
                ToastKind::Error,
                "Atlas encountered an error".into(),
                "a".into(),
            );
        });
        let snapshot = html(&mut dom);
        assert!(snapshot.contains(&format!("style=\"{STACK_STYLE}\"")));
        assert!(STACK_STYLE.starts_with("top:") && STACK_CLASS.contains("right-4"));
        assert!(
            !snapshot.contains("bottom-"),
            "no bottom-anchored stack remains"
        );
        assert_eq!(
            snapshot
                .matches("aria-label=\"Dismiss notification\"")
                .count(),
            3
        );
        assert_eq!(
            snapshot.matches("<button").count(),
            5,
            "two actions and three dismiss buttons"
        );
        let mut timers = take_timers();
        let delays: Vec<i32> = timers.iter().map(|(delay, _)| *delay).collect();
        let (visible, gone) = (VISIBLE_MS as i32, (VISIBLE_MS + FADE_MS) as i32);
        assert_eq!(delays, [visible, gone, visible, gone, visible, gone]);
        timers.sort_by_key(|(delay, _)| *delay);
        let removals = timers.split_off(3);
        for (_, action) in timers {
            dom.in_runtime(action);
        }
        let exiting = state.read();
        assert_eq!(exiting.toasts.len(), 3);
        assert!(exiting
            .toasts
            .iter()
            .all(|toast| exiting.is_exiting(toast.id)));
        drop(exiting);
        for (_, action) in removals {
            dom.in_runtime(action);
        }
        assert!(state.read().toasts.is_empty(), "every kind expires");
        assert!(!html(&mut dom).contains("data-toast-id"));
    }

    #[test]
    fn close_x_fades_then_removes_only_its_notice() {
        take_timers();
        let mut dom = VirtualDom::new(stack_root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        let (first, second) = dom.in_runtime(|| {
            let mut toasts = state.write();
            (
                toasts.push_with_id(ToastKind::Error, "first"),
                toasts.push_with_id(ToastKind::Info, "second"),
            )
        });
        html(&mut dom);
        take_timers();
        dom.in_runtime(|| dismiss(state, first));
        assert!(state.read().is_exiting(first));
        assert!(html(&mut dom).contains("opacity-0"));
        let timers = take_timers();
        assert_eq!(
            timers.iter().map(|(delay, _)| *delay).collect::<Vec<_>>(),
            [FADE_MS as i32]
        );
        for (_, action) in timers {
            dom.in_runtime(action);
        }
        dom.in_runtime(|| dismiss(state, first));
        assert!(
            take_timers().is_empty(),
            "a removed notice cannot be dismissed twice"
        );
        let ids: Vec<u64> = state.read().toasts.iter().map(|toast| toast.id).collect();
        assert_eq!(ids, [second]);
        assert!(!state.read().is_exiting(second));
    }

    #[test]
    fn reactive_viewport_moves_once_without_remounting_deadlines_or_losing_exiting_ids() {
        MOUNTS.with(|mounts| mounts.borrow_mut().clear());
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        let bridge = BRIDGE.with(Cell::get).unwrap();
        assert!(html(&mut dom).contains("data-toast-host=\"root\""));
        for token in ["settings", "nested", "settings"] {
            dom.in_runtime(|| bridge.opened.call(token.into()));
        }
        let snapshot = html(&mut dom);
        assert!(snapshot.contains("data-toast-host=\"nested\""));
        assert_eq!(snapshot.matches("data-toast-id=\"1\"").count(), 1);
        dom.in_runtime(|| {
            state.write().begin_exit(1);
        });
        assert!(html(&mut dom).contains("opacity-0"));
        dom.in_runtime(|| bridge.closed.call("nested".into()));
        assert!(html(&mut dom).contains("data-toast-host=\"settings\""));
        assert!(state.read().is_exiting(1));
        dom.in_runtime(|| bridge.closed.call("settings".into()));
        let snapshot = html(&mut dom);
        assert!(snapshot.contains("data-toast-host=\"root\""));
        assert_eq!(snapshot.matches("data-toast-id=\"2\"").count(), 1);
        MOUNTS.with(|mounts| assert_eq!(&*mounts.borrow(), &[1, 2]));
        dom.in_runtime(|| state.write().remove(1));
        let snapshot = html(&mut dom);
        assert!(!snapshot.contains("notice 1"));
        assert!(snapshot.contains("notice 2"));
    }
}
