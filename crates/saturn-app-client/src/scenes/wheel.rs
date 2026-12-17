use dioxus::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::Element;

fn pixels(mode: u32, delta: f64, viewport: i32) -> f64 {
    match mode {
        0 => delta,
        1 => delta * 16.,
        2 => delta * f64::from(viewport),
        _ => 0.,
    }
}

fn can_scroll(top: i32, range: i32, delta: f64) -> bool {
    // scrollTop truncates fractional endpoints; the layout range rounds.
    range > 0 && if delta < 0. { top > 0 } else { top < range - 1 }
}

fn scroll(target: &Element, mode: u32, delta: f64) {
    target.scroll_by_with_x_and_y(0., pixels(mode, delta, target.client_height()));
}

fn transcript(el: &Element) -> Option<Element> {
    el.closest("#production-shell")
        .ok()??
        .query_selector(".ui-shell-conversation .cv-transcript")
        .ok()?
}

fn owns_scroll(rail: &Element, delta: f64) -> bool {
    can_scroll(
        rail.scroll_top(),
        rail.scroll_height() - rail.client_height(),
        delta,
    )
}

fn has_local_control(target: &Element, rail: &Element) -> bool {
    let mut node = Some(target.clone());
    while let Some(el) = node.filter(|el| el != rail) {
        if el
            .matches("input, select, textarea, dialog, .scene-menu")
            .unwrap_or(false)
        {
            return true;
        }
        if el.scroll_height() > el.client_height() || el.scroll_width() > el.client_width() {
            let style = web_sys::window().and_then(|w| w.get_computed_style(&el).ok().flatten());
            if style.is_some_and(|s| {
                ["overflow-x", "overflow-y"].iter().any(|axis| {
                    matches!(s.get_property_value(axis).as_deref(), Ok("auto" | "scroll"))
                })
            }) {
                return true;
            }
        }
        node = el.parent_element();
    }
    false
}

pub(super) fn from_frame(frame: &Element, mode: u32, delta: f64) {
    let Ok(Some(lane)) = frame.closest(".workspace-lane") else {
        return;
    };
    if lane.matches(".workspace-rail").unwrap_or(false) && !owns_scroll(&lane, delta) {
        if let Some(chat) = transcript(&lane) {
            scroll(&chat, mode, delta);
            return;
        }
    }
    scroll(&lane, mode, delta);
}

pub fn column_wheel(event: WheelEvent) {
    let Some(e) = event.downcast::<web_sys::WheelEvent>() else {
        return;
    };
    if e.default_prevented()
        || e.ctrl_key()
        || e.meta_key()
        || e.alt_key()
        || e.shift_key()
        || e.delta_y() == 0.
    {
        return;
    }
    let Some(target) = e.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
        return;
    };
    if target.matches(".ui-shell-main").unwrap_or(false) {
        // The transcript already handles most empty space, but not the composer row.
        let Ok(Some(composer)) = target.query_selector(".ui-shell-composer") else {
            return;
        };
        let rect = composer.get_bounding_client_rect();
        let x = f64::from(e.client_x());
        if e.client_y() < super::geometry::RAIL_TOP || (rect.left()..rect.right()).contains(&x) {
            return;
        }
    } else if let Ok(Some(rail)) = target.closest(".workspace-rail") {
        if owns_scroll(&rail, e.delta_y()) || has_local_control(&target, &rail) {
            return;
        }
    } else if !matches!(target.closest(".workspace-tab"), Ok(Some(_))) {
        return;
    }
    if let Some(chat) = transcript(&target) {
        e.prevent_default();
        scroll(&chat, e.delta_mode(), e.delta_y());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn columns_yield_to_chat_only_when_the_rail_cannot_move() {
        assert!(!can_scroll(0, 0, 1.));
        assert!(!can_scroll(0, 100, -0.5));
        assert!(can_scroll(0, 100, 0.5));
        assert!(can_scroll(100, 100, -1.));
        assert!(!can_scroll(100, 100, 1.));
        assert!(!can_scroll(536, 537, 1.));
        assert!(can_scroll(535, 537, 1.));
        assert_eq!(pixels(0, -1.25, 700), -1.25);
        assert_eq!(pixels(1, 3., 700), 48.);
        assert_eq!(pixels(2, -1., 700), -700.);
    }
}
