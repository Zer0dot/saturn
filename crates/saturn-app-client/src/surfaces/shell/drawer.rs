use crate::dom;
use dioxus::prelude::*;

const WIDTH_STORAGE_KEY: &str = "saturn_ui_loadout_width";

pub(super) fn bounded_width(value: Option<f64>) -> f64 {
    value
        .filter(|value| value.is_finite())
        .unwrap_or(410.)
        .clamp(340., 620.)
}

pub(super) fn use_width() -> Signal<f64> {
    let width = use_signal(|| {
        bounded_width(dom::stored(WIDTH_STORAGE_KEY).and_then(|stored| stored.parse().ok()))
    });
    use_effect(move || {
        let value = *width.read();
        dom::store(WIDTH_STORAGE_KEY, &value.to_string());
    });
    width
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct DrawerPaint {
    pub visible: bool,
    pub settled: bool,
}

impl DrawerPaint {
    fn measured(width: f64, target: f64) -> Self {
        Self {
            visible: width > 0.5,
            settled: target > 0.5 && width >= target - 0.5,
        }
    }
}

pub(super) fn use_drawer_paint(id: String) -> DrawerPaint {
    let paint = use_signal(DrawerPaint::default);
    dom::use_resize_watch(id, move |id| {
        let drawer = dom::by_id(id)?;
        let inner = drawer.query_selector(".ui-shell-loadout-inner").ok()??;
        let update = {
            let (drawer, inner) = (drawer.clone(), inner.clone());
            move || {
                let measured = DrawerPaint::measured(
                    drawer.get_bounding_client_rect().width(),
                    inner.get_bounding_client_rect().width(),
                );
                dom::set_if_changed(paint, measured);
            }
        };
        update();
        dom::ResizeWatch::new(&[&drawer, &inner], move |_| update())
    });
    let value = *paint.read();
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn per_device_width_defaults_bounds_invalid_storage_and_keeps_design_constraint_sizes() {
        for (stored, width) in [
            (None, 410.),
            (Some(f64::NAN), 410.),
            (Some(f64::INFINITY), 410.),
            (Some(-4.), 340.),
            (Some(800.), 620.),
            (Some(525.), 525.),
            (Some(527.), 527.),
        ] {
            assert_eq!(bounded_width(stored), width);
        }
    }

    #[test]
    fn actual_width_fences_info_until_closed_and_focus_until_settled() {
        assert_eq!(DrawerPaint::measured(0., 410.), DrawerPaint::default());
        assert_eq!(
            DrawerPaint::measured(205., 410.),
            DrawerPaint {
                visible: true,
                settled: false,
            }
        );
        assert!(DrawerPaint::measured(410., 410.).settled);
        assert!(DrawerPaint::measured(332., 332.).settled);
        assert!(!DrawerPaint::measured(10., 0.).settled);
        assert!(DrawerPaint::measured(3., 410.).visible);
    }
}
