use dioxus::prelude::*;

pub(super) const RAIL_TOP: i32 = 65;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Geometry {
    pub(super) start: i32,
    pub(super) end: i32,
    pub(super) left: i32,
    pub(super) right: i32,
    pub(super) top: i32,
    bottom: Option<i32>,
}

#[cfg(any(target_arch = "wasm32", test))]
impl Geometry {
    fn production(viewport: f64, left: f64, right: f64) -> Self {
        // Expanded navigation and Loadout paint above the rails.
        let start = crate::surfaces::shell::SidebarState::RAIL_WIDTH;
        Self {
            start,
            left: (left.floor() as i32 - start).max(0),
            right: ((viewport - right).floor() as i32).max(0),
            top: RAIL_TOP,
            ..Self::default()
        }
    }

    fn legacy(start: f64, available: f64, drawer: f64, top: f64, bottom: f64) -> Self {
        Self {
            start: start.ceil() as i32,
            end: drawer.ceil() as i32,
            left: (available - drawer).max(0.).floor() as i32,
            top: top.ceil() as i32,
            bottom: Some(bottom.ceil() as i32),
            ..Self::default()
        }
    }
}

impl Geometry {
    pub(super) fn rail_style(self) -> String {
        let top = self.top;
        match self.bottom {
            Some(bottom) => format!("top:{top}px;bottom:{bottom}px"),
            // Leave the transcript itself under the pointer below short rails.
            None => format!("top:{top}px;max-height:calc(100% - {top}px)"),
        }
    }
}

pub(super) fn use_geometry() -> Geometry {
    let geometry = use_signal(Geometry::default);
    #[cfg(target_arch = "wasm32")]
    {
        let observer = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None)));
        use_effect(move || *observer.borrow_mut() = Observer::new(geometry));
    }
    geometry()
}

#[cfg(target_arch = "wasm32")]
struct Observer {
    resize: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut()>,
}

#[cfg(target_arch = "wasm32")]
impl Observer {
    fn new(mut geometry: Signal<Geometry>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let document = web_sys::window()?.document()?;
        let (root, column, legacy) =
            if let Some(shell) = document.get_element_by_id("production-shell") {
                let composer = shell.query_selector(".ui-shell-composer").ok()??;
                (shell, composer, false)
            } else {
                let canvas = document.get_element_by_id("legacy-workspace-insets")?;
                let drawer = document.query_selector(".agent-drawer").ok()??;
                (canvas, drawer, true)
            };
        let viewport = document.document_element()?;
        let callback = {
            let viewport = viewport.clone();
            let root = root.clone();
            let column = column.clone();
            wasm_bindgen::closure::Closure::new(move || {
                let bounds = root.get_bounding_client_rect();
                let chat = column.get_bounding_client_rect();
                let next = if legacy {
                    Geometry::legacy(
                        bounds.left(),
                        bounds.width(),
                        chat.width(),
                        bounds.top(),
                        f64::from(viewport.client_height()) - bounds.bottom(),
                    )
                } else {
                    Geometry::production(bounds.width(), chat.left(), chat.right())
                };
                if geometry.try_peek().is_ok_and(|current| *current != next) {
                    geometry.set(next);
                }
            })
        };
        let resize = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        resize.observe(&viewport);
        resize.observe(&root);
        resize.observe(&column);
        Some(Self {
            resize,
            _callback: callback,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for Observer {
    fn drop(&mut self) {
        self.resize.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rails_only_claim_whole_pixels_outside_the_users_chat_column() {
        let standard = Geometry::production(1440., 370., 1070.);
        assert_eq!(
            (standard.start, standard.left, standard.right),
            (46, 324, 370)
        );
        let wide = Geometry::production(1441., 220.5, 1220.5);
        assert_eq!((wide.left, wide.right), (174, 220));
        let mobile = Geometry::production(390., 82., 366.);
        assert_eq!((mobile.left, mobile.right), (36, 24));
    }

    #[test]
    fn chat_rails_stop_at_their_content_or_the_viewport_edge() {
        let chat = Geometry::production(1440., 370., 1070.);
        assert_eq!(chat.rail_style(), "top:65px;max-height:calc(100% - 65px)");
        let canvas = Geometry::legacy(256., 1184., 480., 92., 136.);
        assert_eq!(canvas.rail_style(), "top:92px;bottom:136px");
    }

    #[test]
    fn legacy_preserves_right_pinned_chat_and_canvas_controls() {
        let desktop = Geometry::legacy(256., 1184., 480., 92., 136.);
        assert_eq!(desktop.start + desktop.left, 960);
        assert_eq!(desktop.right, 0);
        let closed = Geometry::legacy(0., 1440., 480., 92., 40.);
        assert_eq!(closed.left, 960);
        let narrow = Geometry::legacy(256., 134., 312., 92., 40.);
        assert_eq!((narrow.left, narrow.right), (0, 0));
    }
}
