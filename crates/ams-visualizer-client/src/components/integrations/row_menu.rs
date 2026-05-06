//! Per-row kebab dropdown for an integration row. Edit · Test (HTTP only) ·
//! Remove. Uses the native HTML Popover API (`popover="auto"`) for
//! light-dismiss, Esc-to-close, and single-click retarget (opening another
//! row's kebab auto-closes this one). Baseline-supported since 2025; no
//! window-level listener, no backdrop, no stop_propagation gymnastics.
//! `popovertarget` on the trigger button toggles the popover natively.

use dioxus::prelude::*;

use crate::models::IntegrationKind;

#[component]
pub fn RowKebabMenu(
    kind: IntegrationKind,
    on_edit: EventHandler<()>,
    on_test: EventHandler<()>,
    on_remove: EventHandler<()>,
) -> Element {
    // Per-instance popover id so each row's button targets only its own menu.
    let popover_id = use_hook(|| {
        format!(
            "kebab-{}",
            (js_sys::Math::random() * 1.0e12) as u64
        )
    });
    let is_http = kind == IntegrationKind::Http;

    rsx! {
        div {
            class: "relative",
            // The row's onclick opens the integration's edit modal — synthetic
            // stop_propagation is fine here since that handler is also Dioxus-side.
            onclick: move |evt| evt.stop_propagation(),
            button {
                class: "px-1.5 py-0.5 text-gray-500 hover:text-gray-200 hover:bg-gray-800 rounded text-sm leading-none",
                popovertarget: popover_id.as_str(),
                "\u{22ee}"
            }
            div {
                id: popover_id.as_str(),
                popover: "auto",
                // Position relative to the trigger button. `popover="auto"`
                // paints the menu in the top layer but its box-model + offset
                // resolution still use the nearest positioned ancestor.
                class: "absolute right-0 top-full mt-1 bg-gray-900 border border-gray-700 rounded shadow-xl min-w-[110px] py-1 m-0",
                button {
                    class: "w-full text-left text-[11px] px-3 py-1 hover:bg-gray-800 text-gray-200",
                    popovertarget: popover_id.as_str(),
                    popovertargetaction: "hide",
                    onclick: move |_| on_edit.call(()),
                    "Edit"
                }
                if is_http {
                    button {
                        class: "w-full text-left text-[11px] px-3 py-1 hover:bg-gray-800 text-gray-200",
                        popovertarget: popover_id.as_str(),
                        popovertargetaction: "hide",
                        onclick: move |_| on_test.call(()),
                        "Test"
                    }
                }
                div { class: "h-px bg-gray-800 my-1" }
                button {
                    class: "w-full text-left text-[11px] px-3 py-1 hover:bg-rose-900/40 text-rose-300",
                    popovertarget: popover_id.as_str(),
                    popovertargetaction: "hide",
                    onclick: move |_| on_remove.call(()),
                    "Remove"
                }
            }
        }
    }
}
