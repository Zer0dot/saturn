use crate::dom;
use dioxus::prelude::*;
use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

pub fn right_edge(id: &str) -> Option<f64> {
    dom::by_id(id).map(|element| element.get_bounding_client_rect().right())
}

pub fn active_menu_point() -> (f64, f64) {
    dom::active().map_or((16., 80.), |element| {
        let rect = element.get_bounding_client_rect();
        (rect.left() + 16., rect.bottom())
    })
}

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
    let menu = dom::by_id(id)?;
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

pub fn use_menu_reflow(id: String, x: f64, y: f64, mut point: Signal<(f64, f64)>) {
    let _listener = use_hook(move || {
        on_resize(move || {
            if let Some(next) = place_menu(&id, x, y) {
                if *point.peek() != next {
                    point.set(next);
                }
            }
        })
    });
}

fn menu_index(len: usize, current: Option<usize>, key: Key) -> Option<usize> {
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

/// Focusable descendants of `id` matching `selector`, in document order.
fn controls(id: &str, selector: &str) -> Vec<HtmlElement> {
    let Some(nodes) = dom::by_id(id).and_then(|root| root.query_selector_all(selector).ok()) else {
        return vec![];
    };
    (0..nodes.length())
        .filter_map(|index| nodes.item(index)?.dyn_into::<HtmlElement>().ok())
        .collect()
}

fn active_index(controls: &[HtmlElement]) -> Option<usize> {
    let active = dom::active();
    controls
        .iter()
        .position(|element| element.is_same_node(active.as_deref()))
}

pub fn move_menu_focus(id: &str, key: Key) {
    let controls = controls(id, "button[role='menuitem']:not(:disabled)");
    if let Some(next) = menu_index(controls.len(), active_index(&controls), key) {
        let _ = controls[next].focus();
    }
}

fn body_or_inside(id: &str) -> bool {
    let active = dom::active();
    let inside = dom::by_id(id)
        .is_some_and(|root| root.contains(active.as_ref().map(|element| element.as_ref())));
    inside || active.is_none_or(|element| element.tag_name() == "BODY")
}

fn restore(opener: Option<HtmlElement>) {
    if let Some(opener) =
        opener.filter(|element| element.is_connected() && element.offset_width() > 0)
    {
        let _ = opener.focus();
    }
}

pub fn use_menu_focus(id: String) {
    let opener =
        use_hook(|| dom::active().and_then(|element| element.dyn_into::<HtmlElement>().ok()));
    use_drop(move || {
        if body_or_inside(&id) {
            restore(opener);
        }
    });
}

pub fn use_narrow() -> bool {
    use_viewport_match(1120., true)
}

pub fn use_compact() -> bool {
    use_viewport_match(900., false)
}

fn use_viewport_match(breakpoint: f64, inclusive: bool) -> bool {
    let mut under = use_signal(move || viewport_under(breakpoint, inclusive));
    let _listener = use_hook(move || {
        on_resize(move || {
            let next = viewport_under(breakpoint, inclusive);
            if *under.peek() != next {
                under.set(next);
            }
        })
    });
    under()
}

fn viewport_under(breakpoint: f64, inclusive: bool) -> bool {
    dom::window()
        .and_then(|window| window.inner_width().ok())
        .and_then(|value| value.as_f64())
        .is_some_and(|width| viewport_matches(width, breakpoint, inclusive))
}

fn viewport_matches(width: f64, breakpoint: f64, inclusive: bool) -> bool {
    width < breakpoint || inclusive && width == breakpoint
}

fn on_resize(mut changed: impl FnMut() + 'static) -> Option<Rc<dom::Listener>> {
    let window = dom::window()?;
    let listener = dom::add_listener(&window, "resize", move |_| changed());
    Some(Rc::new(listener))
}

#[derive(Default)]
struct DrawerFocus {
    open: bool,
    narrow: bool,
    settled: bool,
    opener: Option<HtmlElement>,
}

pub fn use_drawer_focus(id: String, open: bool, narrow: bool, settled: bool, visible: bool) {
    let focus = use_hook(|| Rc::new(RefCell::new(DrawerFocus::default())));
    focus.borrow_mut().prepare(open);
    use_effect(use_reactive!(|id, open, narrow, settled, visible| {
        focus
            .borrow_mut()
            .update(&id, open, narrow, settled, visible);
    }));
}

impl DrawerFocus {
    fn prepare(&mut self, open: bool) {
        if open && !self.open && self.opener.is_none() {
            self.opener = dom::active().and_then(|element| element.dyn_into().ok());
        }
    }

    fn update(&mut self, id: &str, open: bool, narrow: bool, settled: bool, visible: bool) {
        let drawer = dom::by_id(id);
        let active = dom::active();
        let inside = drawer
            .as_ref()
            .is_some_and(|drawer| drawer.contains(active.as_ref().map(|element| element.as_ref())));
        let info_opener = self.opener.as_ref().is_some_and(|element| {
            element
                .class_name()
                .split_whitespace()
                .any(|class| class == "ui-shell-info")
        });
        let from_body_or_opener = active
            .as_ref()
            .is_none_or(|element| element.tag_name() == "BODY")
            || active.as_ref().is_some_and(|element| {
                self.opener
                    .as_ref()
                    .is_some_and(|opener| element.is_same_node(Some(opener)))
            });
        if focus_on_open(
            self.settled,
            self.narrow,
            open,
            narrow,
            settled,
            info_opener,
        ) && !inside
            && (narrow || from_body_or_opener)
        {
            if let Some(control) = drawer
                .as_ref()
                .and_then(|drawer| {
                    drawer
                        .query_selector(".ui-shell-loadout-close")
                        .ok()
                        .flatten()
                })
                .and_then(|control| control.dyn_into::<HtmlElement>().ok())
            {
                let _ = control.focus();
            }
        }
        if !open && !visible {
            if body_or_inside(id) {
                restore(self.opener.take());
            }
            self.opener = None;
        }
        self.open = open;
        self.narrow = narrow;
        self.settled = settled;
    }
}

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
    let selector = "button:not(:disabled),input:not(:disabled),select:not(:disabled),textarea:not(:disabled),a[href],[tabindex]:not([tabindex='-1'])";
    let controls: Vec<_> = controls(id, selector)
        .into_iter()
        .filter(|element| {
            element.tab_index() >= 0 && (element.offset_width() > 0 || element.offset_height() > 0)
        })
        .collect();
    let Some(index) = wrap_index(controls.len(), active_index(&controls), backwards) else {
        return false;
    };
    let _ = controls[index].focus();
    true
}

pub fn native_dialog_active() -> bool {
    dom::document()
        .and_then(|document| document.query_selector("dialog[open]").ok().flatten())
        .is_some()
}

/// Read the shell's inherited CSS media marker without adding a web-sys feature
/// or a global media listener. CSS settles immediately; the quote task then stops.
pub fn motion_reduced(id: &str) -> bool {
    dom::window().is_some_and(|window| {
        dom::by_id(id)
            .and_then(|element| window.get_computed_style(&element).ok().flatten())
            .and_then(|style| style.get_property_value("--ui-shell-motion-reduced").ok())
            .is_some_and(|value| value.trim() == "1")
    })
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
