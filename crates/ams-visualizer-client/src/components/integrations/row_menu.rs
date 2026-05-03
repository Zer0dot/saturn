//! Per-row kebab dropdown for an integration row. Edit · Test (HTTP only) ·
//! Remove. Closes on outside-click via a window-level mousedown listener
//! registered while open.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::helpers::dom::{add_listener, ListenerHandle};
use crate::models::IntegrationKind;

#[component]
pub fn RowKebabMenu(
    kind: IntegrationKind,
    on_edit: EventHandler<()>,
    on_test: EventHandler<()>,
    on_remove: EventHandler<()>,
) -> Element {
    let mut open = use_signal(|| false);
    let listeners: Rc<RefCell<Vec<ListenerHandle>>> =
        use_hook(|| Rc::new(RefCell::new(Vec::new())));

    // The signal read MUST happen inside the effect closure — that's what
    // subscribes the effect to `open` changes. Reading outside subscribes
    // the component but Dioxus 0.7's effect won't re-run unless its closure
    // body reads a signal.
    let listeners_for_effect = listeners.clone();
    use_effect(move || {
        let is_open = open();
        if is_open {
            if let Some(window) = web_sys::window() {
                let target: web_sys::EventTarget = window.into();
                let handle = add_listener(&target, "mousedown", move |evt| {
                    // Close on any outside click. The button click and menu
                    // item clicks call stop_propagation in the rsx below so
                    // the listener doesn't see them.
                    if evt.target().is_some() {
                        open.set(false);
                    }
                });
                listeners_for_effect.borrow_mut().push(handle);
            }
        } else {
            listeners_for_effect.borrow_mut().clear();
        }
    });

    let is_http = kind == IntegrationKind::Http;

    rsx! {
        div {
            class: "relative",
            onmousedown: move |evt| evt.stop_propagation(),
            onclick: move |evt| evt.stop_propagation(),
            button {
                class: "px-1.5 py-0.5 text-gray-500 hover:text-gray-200 hover:bg-gray-800 rounded text-sm leading-none",
                onclick: move |_| {
                    let cur = open();
                    open.set(!cur);
                },
                "\u{22ee}"
            }
            if open() {
                div {
                    class: "absolute right-0 top-full mt-1 z-30 bg-gray-900 border border-gray-700 rounded shadow-xl min-w-[110px] py-1",
                    button {
                        class: "w-full text-left text-[11px] px-3 py-1 hover:bg-gray-800 text-gray-200",
                        onclick: move |_| {
                            open.set(false);
                            on_edit.call(());
                        },
                        "Edit"
                    }
                    if is_http {
                        button {
                            class: "w-full text-left text-[11px] px-3 py-1 hover:bg-gray-800 text-gray-200",
                            onclick: move |_| {
                                open.set(false);
                                on_test.call(());
                            },
                            "Test"
                        }
                    }
                    div { class: "h-px bg-gray-800 my-1" }
                    button {
                        class: "w-full text-left text-[11px] px-3 py-1 hover:bg-rose-900/40 text-rose-300",
                        onclick: move |_| {
                            open.set(false);
                            on_remove.call(());
                        },
                        "Remove"
                    }
                }
            }
        }
    }
}
