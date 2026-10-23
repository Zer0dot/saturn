pub fn editing() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(element) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
        {
            return matches!(element.tag_name().as_str(), "INPUT" | "TEXTAREA" | "SELECT")
                || element
                    .get_attribute("contenteditable")
                    .is_some_and(|value| value != "false");
        }
    }
    false
}
pub fn capture(id: &str, pointer: i32, active: bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(element) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        if active {
            let _ = element.set_pointer_capture(pointer);
        } else {
            let _ = element.release_pointer_capture(pointer);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, pointer, active);
}

use dioxus::prelude::*;

pub fn use_narrow() -> bool {
    use_viewport_under(1440.)
}
fn use_viewport_under(breakpoint: f64) -> bool {
    let mut under = use_signal(move || viewport_under(breakpoint));
    let _listener = use_hook(move || {
        ResizeListener::new(move || {
            let next = viewport_under(breakpoint);
            if *under.peek() != next {
                under.set(next);
            }
        })
    });
    under()
}
fn viewport_under(breakpoint: f64) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.inner_width().ok())
            .and_then(|value| value.as_f64())
            .is_some_and(|width| width < breakpoint)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = breakpoint;
        false
    }
}
pub fn use_compact() -> bool {
    use_viewport_under(900.)
}
#[cfg(target_arch = "wasm32")]
struct ResizeListener(wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>);
#[cfg(not(target_arch = "wasm32"))]
struct ResizeListener;
impl ResizeListener {
    fn new(mut on_resize: impl FnMut() + 'static) -> std::rc::Rc<Self> {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            let listener = wasm_bindgen::closure::Closure::new(move |_| on_resize());
            if let Some(window) = web_sys::window() {
                let _ = window
                    .add_event_listener_with_callback("resize", listener.as_ref().unchecked_ref());
            }
            std::rc::Rc::new(Self(listener))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = &mut on_resize;
            std::rc::Rc::new(Self)
        }
    }
}
#[cfg(target_arch = "wasm32")]
impl Drop for ResizeListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        if let Some(window) = web_sys::window() {
            let _ = window
                .remove_event_listener_with_callback("resize", self.0.as_ref().unchecked_ref());
        }
    }
}

#[derive(Default)]
struct DrawerFocus {
    open: bool,
    narrow: bool,
    #[cfg(target_arch = "wasm32")]
    opener: Option<web_sys::HtmlElement>,
}
pub fn use_drawer_focus(id: String, open: bool, narrow: bool) {
    let focus = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(DrawerFocus::default())));
    focus.borrow_mut().prepare(open);
    use_effect(use_reactive!(|id, open, narrow| {
        focus.borrow_mut().update(&id, open, narrow);
    }));
}
impl DrawerFocus {
    fn prepare(&mut self, open: bool) {
        #[cfg(target_arch = "wasm32")]
        if open && !self.open {
            use wasm_bindgen::JsCast;
            self.opener = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.active_element())
                .and_then(|element| element.dyn_into().ok());
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = open;
    }
    fn update(&mut self, id: &str, open: bool, narrow: bool) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(document) = web_sys::window().and_then(|window| window.document()) {
                let drawer = document.get_element_by_id(id);
                let active = document.active_element();
                let inside = drawer.as_ref().is_some_and(|drawer| {
                    drawer.contains(active.as_ref().map(|element| element.as_ref()))
                });
                if focus_on_open(self.open, self.narrow, open, narrow) && !inside {
                    if let Some(control) = drawer_controls(id).first() {
                        let _ = control.focus();
                    }
                }
                if self.open && !open {
                    if let Some(opener) = self
                        .opener
                        .take()
                        .filter(|element| element.is_connected() && element.offset_width() > 0)
                    {
                        let _ = opener.focus();
                    }
                    self.opener = None;
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = id;
        self.open = open;
        self.narrow = narrow;
    }
}
#[cfg(any(target_arch = "wasm32", test))]
fn focus_on_open(was_open: bool, was_narrow: bool, open: bool, narrow: bool) -> bool {
    open && narrow && (!was_open || !was_narrow)
}
#[cfg(target_arch = "wasm32")]
fn drawer_controls(id: &str) -> Vec<web_sys::HtmlElement> {
    use wasm_bindgen::JsCast;
    let Some(drawer) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(id))
    else {
        return vec![];
    };
    let selector = "button:not(:disabled),input:not(:disabled),select:not(:disabled),textarea:not(:disabled),a[href],[tabindex]:not([tabindex='-1'])";
    let Ok(nodes) = drawer.query_selector_all(selector) else {
        return vec![];
    };
    (0..nodes.length())
        .filter_map(|index| {
            nodes
                .item(index)
                .and_then(|node| node.dyn_into::<web_sys::HtmlElement>().ok())
        })
        .filter(|element| {
            element.tab_index() >= 0 && (element.offset_width() > 0 || element.offset_height() > 0)
        })
        .collect()
}
#[cfg(any(target_arch = "wasm32", test))]
fn wrap_index(length: usize, current: Option<usize>, backwards: bool) -> Option<usize> {
    if length == 0 {
        return None;
    }
    match (current, backwards) {
        (None | Some(0), true) => Some(length - 1),
        (None, false) => Some(0),
        (Some(index), false) if index == length - 1 => Some(0),
        _ => None,
    }
}
pub fn wrap_drawer_focus(id: &str, backwards: bool) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let controls = drawer_controls(id);
        let active = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element());
        let index = controls
            .iter()
            .position(|element| element.is_same_node(active.as_deref()));
        if let Some(index) = wrap_index(controls.len(), index, backwards) {
            let _ = controls[index].focus();
            return true;
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, backwards);
    false
}
pub fn native_dialog_active() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.query_selector("dialog[open]").ok().flatten())
            .is_some()
    }
    #[cfg(not(target_arch = "wasm32"))]
    false
}

/// Read the shell's inherited CSS media marker without adding a web-sys feature
/// or a global media listener. CSS settles immediately; the quote task then stops.
pub fn motion_reduced(id: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window().is_some_and(|window| {
            window
                .document()
                .and_then(|document| document.get_element_by_id(id))
                .and_then(|element| window.get_computed_style(&element).ok().flatten())
                .and_then(|style| style.get_property_value("--ui-shell-motion-reduced").ok())
                .is_some_and(|value| value.trim() == "1")
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = id;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wide_open_or_reflow_never_forces_focus() {
        assert!(!focus_on_open(false, false, true, false));
        assert!(!focus_on_open(true, true, true, false));
        assert!(!focus_on_open(true, true, true, true));
        assert!(!focus_on_open(true, true, false, true));
        assert!(focus_on_open(false, false, true, true));
        assert!(focus_on_open(true, false, true, true));
    }
    #[test]
    fn tab_cycles_only_at_modal_edges() {
        assert_eq!(wrap_index(3, Some(2), false), Some(0));
        assert_eq!(wrap_index(3, Some(0), true), Some(2));
        assert_eq!(wrap_index(3, Some(1), false), None);
        assert_eq!(wrap_index(3, None, false), Some(0));
        assert_eq!(wrap_index(0, None, false), None);
    }
}
