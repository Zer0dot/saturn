use dioxus::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

/// Optional app bridge; the UI library does not own notification models or deadlines.
#[derive(Clone, Copy)]
pub struct DialogNotificationHost {
    pub opened: Callback<String>,
    pub closed: Callback<String>,
    pub viewport: Callback<String, Element>,
}

fn host_token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("dialog-host-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

struct DialogCloseListener {
    #[cfg(target_arch = "wasm32")]
    element: web_sys::HtmlDialogElement,
    #[cfg(target_arch = "wasm32")]
    callback: wasm_bindgen::closure::Closure<dyn FnMut()>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for DialogCloseListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        let _ = self
            .element
            .remove_event_listener_with_callback("close", self.callback.as_ref().unchecked_ref());
    }
}

fn listen_close(id: &str, close: impl FnMut() + 'static) -> Option<DialogCloseListener> {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()?
            .document()?
            .get_element_by_id(id)?
            .dyn_into::<web_sys::HtmlDialogElement>()
            .ok()?;
        let callback = wasm_bindgen::closure::Closure::wrap(Box::new(close) as Box<dyn FnMut()>);
        element
            .add_event_listener_with_callback("close", callback.as_ref().unchecked_ref())
            .ok()?;
        Some(DialogCloseListener { element, callback })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (id, close);
        None
    }
}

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

fn show_modal(id: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(id))
            .and_then(|element| element.dyn_into::<web_sys::HtmlDialogElement>().ok())
            .is_some_and(|dialog| dialog.show_modal().is_ok())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = id;
        false
    }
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
    use super::*;

    #[test]
    fn ssr_optional_bridge_does_not_register_or_close_an_unopened_native_dialog() {
        fn root() -> Element {
            let opened = use_callback(|_: String| panic!("SSR cannot open a native dialog"));
            let closed = use_callback(|_: String| panic!("an unregistered host cannot be closed"));
            let viewport = use_callback(|_: String| rsx! {});
            use_context_provider(|| DialogNotificationHost {
                opened,
                closed,
                viewport,
            });
            rsx! { DialogFrame { id: "optional", title: "Optional bridge", on_close: |_| {}, "Content" } }
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        assert!(dioxus_ssr::render(&dom).contains("Content"));
        drop(dom);
    }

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
    let notifications = use_hook(try_consume_context::<DialogNotificationHost>);
    let token = use_hook(host_token);
    let registered = use_hook(|| Rc::new(Cell::new(false)));
    let listener = use_hook(|| Rc::new(RefCell::new(None::<DialogCloseListener>)));
    let drop_listener = listener.clone();
    let drop_id = id.clone();
    let drop_token = token.clone();
    let drop_registered = registered.clone();
    use_drop(move || {
        drop_listener.borrow_mut().take();
        if drop_registered.replace(false) {
            if let Some(host) = notifications {
                host.closed.call(drop_token);
            }
        }
        focus.restore(&drop_id);
    });
    let mount_token = token.clone();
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
            onmounted: move |_| {
                if !registered.get() && show_modal(&mount_id) {
                    registered.set(true);
                    let close_registered = registered.clone();
                    let close_token = mount_token.clone();
                    *listener.borrow_mut() = listen_close(&mount_id, move || {
                        if close_registered.replace(false) {
                            if let Some(host) = notifications { host.closed.call(close_token.clone()); }
                        }
                    });
                    if let Some(host) = notifications { host.opened.call(mount_token.clone()); }
                }
            },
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
            {notifications.map(|host| host.viewport.call(token.clone())).unwrap_or_else(|| rsx! {})}
        }
    }
}
