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

pub fn right_edge(id: &str) -> Option<f64> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()?
            .document()?
            .get_element_by_id(id)
            .map(|element| element.get_bounding_client_rect().right())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = id;
        None
    }
}

pub fn active_menu_point() -> (f64, f64) {
    #[cfg(target_arch = "wasm32")]
    if let Some(element) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element())
    {
        let rect = element.get_bounding_client_rect();
        return (rect.left() + 16., rect.bottom());
    }
    (16., 80.)
}
#[cfg(any(target_arch = "wasm32", test))]
fn menu_point(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    root_width: f64,
    root_height: f64,
) -> (f64, f64) {
    let finite = |value: f64| if value.is_finite() { value } else { 8. };
    (
        finite(x).clamp(8., (root_width - width - 8.).max(8.)),
        finite(y).clamp(8., (root_height - height - 8.).max(8.)),
    )
}
pub fn place_menu(id: &str, x: f64, y: f64) -> Option<(f64, f64)> {
    #[cfg(target_arch = "wasm32")]
    {
        let menu = web_sys::window()?.document()?.get_element_by_id(id)?;
        let root = menu.closest(".ui-shell").ok()??.get_bounding_client_rect();
        let rect = menu.get_bounding_client_rect();
        Some(menu_point(
            x - root.left(),
            y - root.top(),
            rect.width(),
            rect.height(),
            root.width(),
            root.height(),
        ))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (id, x, y);
        None
    }
}
pub fn use_menu_reflow(id: String, x: f64, y: f64, mut point: Signal<(f64, f64)>) {
    let _listener = use_hook(move || {
        ResizeListener::new(move || {
            if let Some(next) = place_menu(&id, x, y) {
                if *point.peek() != next {
                    point.set(next);
                }
            }
        })
    });
}

#[cfg(any(target_arch = "wasm32", test))]
fn menu_index(len: usize, current: Option<usize>, key: dioxus::prelude::Key) -> Option<usize> {
    use dioxus::prelude::Key;
    if len == 0 {
        return None;
    }
    Some(match key {
        Key::Home => 0,
        Key::End => len - 1,
        Key::ArrowUp => current
            .map(|index| (index + len - 1) % len)
            .unwrap_or(len - 1),
        Key::ArrowDown => current.map(|index| (index + 1) % len).unwrap_or(0),
        _ => return None,
    })
}
pub fn move_menu_focus(id: &str, key: dioxus::prelude::Key) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let Some(menu) = document.get_element_by_id(id) else {
            return;
        };
        let Ok(nodes) = menu.query_selector_all("button[role='menuitem']:not(:disabled)") else {
            return;
        };
        let controls: Vec<_> = (0..nodes.length())
            .filter_map(|index| nodes.item(index)?.dyn_into::<web_sys::HtmlElement>().ok())
            .collect();
        let active = document.active_element();
        let current = controls
            .iter()
            .position(|element| element.is_same_node(active.as_deref()));
        if let Some(next) = menu_index(controls.len(), current, key) {
            let _ = controls[next].focus();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, key);
}
pub fn use_menu_focus(id: String) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        let opener = use_hook(|| {
            web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.active_element())
                .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
        });
        use_drop(move || {
            if let Some(document) = web_sys::window().and_then(|window| window.document()) {
                let active = document.active_element();
                let inside = document.get_element_by_id(&id).is_some_and(|menu| {
                    menu.contains(active.as_ref().map(|element| element.as_ref()))
                });
                let body = active.is_none_or(|element| element.tag_name() == "BODY");
                if inside || body {
                    if let Some(opener) = opener
                        .filter(|element| element.is_connected() && element.offset_width() > 0)
                    {
                        let _ = opener.focus();
                    }
                }
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

use dioxus::prelude::*;

pub fn use_narrow() -> bool {
    use_viewport_match(1120., true)
}
fn use_viewport_under(breakpoint: f64) -> bool {
    use_viewport_match(breakpoint, false)
}
fn use_viewport_match(breakpoint: f64, inclusive: bool) -> bool {
    let mut under = use_signal(move || viewport_under(breakpoint, inclusive));
    let _listener = use_hook(move || {
        ResizeListener::new(move || {
            let next = viewport_under(breakpoint, inclusive);
            if *under.peek() != next {
                under.set(next);
            }
        })
    });
    under()
}
fn viewport_under(breakpoint: f64, inclusive: bool) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()
            .and_then(|window| window.inner_width().ok())
            .and_then(|value| value.as_f64())
            .is_some_and(|width| viewport_matches(width, breakpoint, inclusive))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (breakpoint, inclusive);
        false
    }
}
#[cfg(any(target_arch = "wasm32", test))]
fn viewport_matches(width: f64, breakpoint: f64, inclusive: bool) -> bool {
    width < breakpoint || inclusive && width == breakpoint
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
    settled: bool,
    #[cfg(target_arch = "wasm32")]
    opener: Option<web_sys::HtmlElement>,
}
pub fn use_drawer_focus(id: String, open: bool, narrow: bool, settled: bool, visible: bool) {
    let focus = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(DrawerFocus::default())));
    focus.borrow_mut().prepare(open);
    use_effect(use_reactive!(|id, open, narrow, settled, visible| {
        focus
            .borrow_mut()
            .update(&id, open, narrow, settled, visible);
    }));
}
impl DrawerFocus {
    fn prepare(&mut self, open: bool) {
        #[cfg(target_arch = "wasm32")]
        if open && !self.open && self.opener.is_none() {
            use wasm_bindgen::JsCast;
            self.opener = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.active_element())
                .and_then(|element| element.dyn_into().ok());
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = open;
    }
    fn update(&mut self, id: &str, open: bool, narrow: bool, settled: bool, visible: bool) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(document) = web_sys::window().and_then(|window| window.document()) {
                let drawer = document.get_element_by_id(id);
                let active = document.active_element();
                let inside = drawer.as_ref().is_some_and(|drawer| {
                    drawer.contains(active.as_ref().map(|element| element.as_ref()))
                });
                let info_opener = self.opener.as_ref().is_some_and(|element| {
                    element
                        .class_name()
                        .split_whitespace()
                        .any(|class| class == "ui-shell-info")
                });
                if focus_on_open(
                    self.settled,
                    self.narrow,
                    open,
                    narrow,
                    settled,
                    info_opener,
                ) && !inside
                    && (narrow
                        || active
                            .as_ref()
                            .is_none_or(|element| element.tag_name() == "BODY")
                        || active.as_ref().is_some_and(|element| {
                            self.opener
                                .as_ref()
                                .is_some_and(|opener| element.is_same_node(Some(opener)))
                        }))
                {
                    use wasm_bindgen::JsCast;
                    if let Some(control) = drawer
                        .as_ref()
                        .and_then(|drawer| {
                            drawer
                                .query_selector(".ui-shell-loadout-close")
                                .ok()
                                .flatten()
                        })
                        .and_then(|control| control.dyn_into::<web_sys::HtmlElement>().ok())
                    {
                        let _ = control.focus();
                    }
                }
                if !open && !visible {
                    if let Some(opener) = self
                        .opener
                        .take()
                        .filter(|element| element.is_connected() && element.offset_width() > 0)
                    {
                        let body_focused = active
                            .as_ref()
                            .is_none_or(|element| element.tag_name() == "BODY");
                        if inside || body_focused {
                            let _ = opener.focus();
                        }
                    }
                    self.opener = None;
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (id, visible);
        self.open = open;
        self.narrow = narrow;
        self.settled = settled;
    }
}
#[cfg(any(target_arch = "wasm32", test))]
fn focus_on_open(
    was_settled: bool,
    was_narrow: bool,
    open: bool,
    narrow: bool,
    settled: bool,
    info_opener: bool,
) -> bool {
    open && settled && (!was_settled || narrow && !was_narrow) && (narrow || info_opener)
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
    fn menu_geometry_and_keys_stay_inside_shell_and_skip_no_action_assumptions() {
        assert_eq!(menu_point(390., 820., 204., 300., 390., 844.), (178., 536.));
        assert_eq!(menu_point(f64::NAN, -4., 204., 100., 312., 200.), (8., 8.));
        assert_eq!(menu_index(3, Some(2), Key::ArrowDown), Some(0));
        assert_eq!(menu_index(3, Some(0), Key::ArrowUp), Some(2));
        assert_eq!(menu_index(3, Some(1), Key::Home), Some(0));
        assert_eq!(menu_index(3, Some(1), Key::End), Some(2));
        assert_eq!(menu_index(0, None, Key::Home), None);
    }

    #[test]
    fn focus_waits_for_actual_paint_and_wide_only_hands_off_from_info() {
        assert!(!focus_on_open(false, false, true, false, false, true));
        assert!(!focus_on_open(false, false, true, false, true, false));
        assert!(focus_on_open(false, false, true, false, true, true));
        assert!(focus_on_open(false, false, true, true, true, false));
        assert!(focus_on_open(true, false, true, true, true, false));
        assert!(!focus_on_open(true, true, true, true, true, true));
        assert!(!focus_on_open(true, true, false, true, true, true));
    }
    #[test]
    fn inspector_overlay_matches_the_design_breakpoint_without_changing_compact_navigation() {
        assert!(viewport_matches(720., 1120., true));
        assert!(viewport_matches(1120., 1120., true));
        assert!(!viewport_matches(1120.5, 1120., true));
        assert!(viewport_matches(899., 900., false));
        assert!(!viewport_matches(900., 900., false));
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
