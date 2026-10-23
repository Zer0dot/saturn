use dioxus::prelude::*;

#[derive(Clone, Default)]
struct DialogFocus {
    #[cfg(target_arch = "wasm32")]
    opener: Option<web_sys::HtmlElement>,
}

impl DialogFocus {
    fn capture() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            Self {
                opener: web_sys::window()
                    .and_then(|window| window.document())
                    .and_then(|document| document.active_element())
                    .and_then(|element| element.dyn_into().ok()),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        Self::default()
    }

    fn restore(self, id: &str) {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            if let Some(dialog) = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.get_element_by_id(id))
                .and_then(|element| element.dyn_into::<web_sys::HtmlDialogElement>().ok())
            {
                dialog.close();
            }
            if let Some(opener) = self.opener.filter(|element| element.is_connected()) {
                let _ = opener.focus();
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = id;
    }
}

/// Native-dialog backdrop events target the dialog itself; bounds distinguish
/// them from clicks on its own padding or descendants.
fn outside_dialog(id: &str, x: f64, y: f64) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(dialog) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(id))
        {
            let rect = dialog.get_bounding_client_rect();
            return x < rect.left() || x > rect.right() || y < rect.top() || y > rect.bottom();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, x, y);
    false
}

fn show_modal(id: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        if let Some(dialog) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(id))
            .and_then(|element| element.dyn_into::<web_sys::HtmlDialogElement>().ok())
        {
            let _ = dialog.show_modal();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

#[cfg(any(target_arch = "wasm32", test))]
fn wrap_target(len: usize, current: Option<usize>, backwards: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match (current, backwards) {
        (None | Some(0), true) => Some(len - 1),
        (None, false) => Some(0),
        (Some(index), false) if index == len - 1 => Some(0),
        _ => None,
    }
}

fn wrap_focus(id: &str, backwards: bool) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return false;
        };
        let Some(dialog) = document.get_element_by_id(id) else {
            return false;
        };
        let selector = "button:not(:disabled),input:not(:disabled),select:not(:disabled),textarea:not(:disabled),a[href],summary,[tabindex]:not([tabindex='-1'])";
        let Ok(nodes) = dialog.query_selector_all(selector) else {
            return false;
        };
        let mut controls = Vec::new();
        for index in 0..nodes.length() {
            if let Some(control) = nodes
                .item(index)
                .and_then(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
            {
                if control.tab_index() >= 0
                    && (control.offset_width() > 0 || control.offset_height() > 0)
                {
                    controls.push(control);
                }
            }
        }
        let active = document.active_element();
        let current = controls
            .iter()
            .position(|control| control.is_same_node(active.as_deref()));
        if let Some(index) = wrap_target(controls.len(), current, backwards) {
            let _ = controls[index].focus();
            return true;
        }
        controls.is_empty()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (id, backwards);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::wrap_target;

    #[test]
    fn tab_wraps_only_at_the_edges_or_without_a_current_control() {
        assert_eq!(wrap_target(3, Some(2), false), Some(0));
        assert_eq!(wrap_target(3, Some(0), true), Some(2));
        assert_eq!(wrap_target(3, Some(1), false), None);
        assert_eq!(wrap_target(3, Some(1), true), None);
        assert_eq!(wrap_target(3, None, false), Some(0));
        assert_eq!(wrap_target(1, Some(0), true), Some(0));
        assert_eq!(wrap_target(0, None, false), None);
    }
}

#[component]
pub fn DialogFrame(
    id: String,
    title: String,
    #[props(default)] class: String,
    on_close: EventHandler<()>,
    children: Element,
) -> Element {
    let focus = use_hook(DialogFocus::capture);
    let drop_id = id.clone();
    use_drop(move || focus.restore(&drop_id));
    let title_id = format!("{id}-title");
    let mount_id = id.clone();
    let keyboard_id = id.clone();
    let pointer_down_id = id.clone();
    let pointer_up_id = id.clone();
    let mut outside_pointer = use_signal(|| None::<i32>);
    let close_label = format!("Close {title}");
    rsx! {
        dialog {
            id,
            class: "saturn-ui ui-dialog {class}",
            aria_labelledby: title_id.clone(),
            onmounted: move |_| show_modal(&mount_id),
            onpointerdown: move |event| {
                use dioxus::html::input_data::MouseButton;
                let point = event.client_coordinates();
                let started_outside = event.is_primary()
                    && event.trigger_button() == Some(MouseButton::Primary)
                    && outside_dialog(&pointer_down_id, point.x, point.y);
                outside_pointer.set(started_outside.then(|| event.pointer_id()));
            },
            onpointerup: move |event| {
                let started_outside = *outside_pointer.peek() == Some(event.pointer_id());
                outside_pointer.set(None);
                let point = event.client_coordinates();
                if started_outside && outside_dialog(&pointer_up_id, point.x, point.y) {
                    on_close.call(());
                }
            },
            onpointercancel: move |_| outside_pointer.set(None),
            oncancel: move |event| {
                event.prevent_default();
                on_close.call(());
            },
            onkeydown: move |event| {
                if event.key() == Key::Tab && wrap_focus(&keyboard_id, event.modifiers().shift()) {
                    event.prevent_default();
                }
            },
            header { class: "ui-dialog-header",
                h1 { id: title_id, "{title}" }
                button {
                    class: "ui-icon-button",
                    r#type: "button",
                    aria_label: close_label,
                    onclick: move |_| on_close.call(()),
                    "×"
                }
            }
            {children}
        }
    }
}
