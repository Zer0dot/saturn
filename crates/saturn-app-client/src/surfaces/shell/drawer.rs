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
        #[cfg(target_arch = "wasm32")]
        let stored = web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .and_then(|storage| storage.get_item(WIDTH_STORAGE_KEY).ok().flatten())
            .and_then(|stored| stored.parse().ok());
        #[cfg(not(target_arch = "wasm32"))]
        let stored = None;
        bounded_width(stored)
    });
    use_effect(move || {
        let value = *width.read();
        #[cfg(target_arch = "wasm32")]
        if let Some(storage) =
            web_sys::window().and_then(|window| window.local_storage().ok().flatten())
        {
            let _ = storage.set_item(WIDTH_STORAGE_KEY, &value.to_string());
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (WIDTH_STORAGE_KEY, value);
    });
    width
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct DrawerPaint {
    pub visible: bool,
    pub settled: bool,
    pub progress: f64,
}

impl DrawerPaint {
    #[cfg(any(target_arch = "wasm32", test))]
    fn measured(width: f64, target: f64) -> Self {
        Self {
            visible: width > 0.5,
            settled: target > 0.5 && width >= target - 0.5,
            progress: if target > 0.5 {
                (width / target).clamp(0., 1.)
            } else {
                0.
            },
        }
    }
}

pub(super) fn use_drawer_paint(id: String) -> DrawerPaint {
    let paint = use_signal(DrawerPaint::default);
    #[cfg(target_arch = "wasm32")]
    {
        let observer =
            use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<DrawerObserver>)));
        use_effect(use_reactive!(|id| {
            *observer.borrow_mut() = DrawerObserver::new(&id, paint);
        }));
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
    let value = *paint.read();
    value
}

#[cfg(target_arch = "wasm32")]
struct DrawerObserver {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

#[cfg(target_arch = "wasm32")]
impl DrawerObserver {
    fn new(id: &str, paint: Signal<DrawerPaint>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let document = web_sys::window()?.document()?;
        let drawer = document.get_element_by_id(id)?;
        let inner = drawer.query_selector(".ui-shell-loadout-inner").ok()??;
        let update = {
            let drawer = drawer.clone();
            let inner = inner.clone();
            move || {
                let measured = DrawerPaint::measured(
                    drawer.get_bounding_client_rect().width(),
                    inner.get_bounding_client_rect().width(),
                );
                let mut paint = paint;
                if let Ok(mut current) = paint.try_write() {
                    if *current != measured {
                        *current = measured;
                    }
                };
            }
        };
        update();
        let callback = wasm_bindgen::closure::Closure::new(
            move |_: js_sys::Array, _: web_sys::ResizeObserver| update(),
        );
        let observer = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        observer.observe(&drawer);
        observer.observe(&inner);
        Some(Self {
            observer,
            _callback: callback,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for DrawerObserver {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn per_device_width_defaults_bounds_invalid_storage_and_keeps_design_constraint_sizes() {
        assert_eq!(bounded_width(None), 410.);
        assert_eq!(bounded_width(Some(f64::NAN)), 410.);
        assert_eq!(bounded_width(Some(f64::INFINITY)), 410.);
        assert_eq!(bounded_width(Some(-4.)), 340.);
        assert_eq!(bounded_width(Some(800.)), 620.);
        assert_eq!(bounded_width(Some(525.)), 525.);
        assert_eq!(bounded_width(Some(527.)), 527.);
    }

    #[test]
    fn actual_width_fences_info_until_closed_and_focus_until_settled() {
        assert_eq!(DrawerPaint::measured(0., 410.), DrawerPaint::default());
        assert_eq!(
            DrawerPaint::measured(205., 410.),
            DrawerPaint {
                visible: true,
                settled: false,
                progress: 0.5,
            }
        );
        assert!(DrawerPaint::measured(410., 410.).settled);
        assert!(DrawerPaint::measured(332., 332.).settled);
        assert!(!DrawerPaint::measured(10., 0.).settled);
        assert!(DrawerPaint::measured(3., 410.).visible);
    }
}
