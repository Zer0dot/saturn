//! Fixed split rings; only their light moves. The label uses the same projected light.
use dioxus::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug)]
struct Light {
    x: f64,
    y: f64,
    projected_x: f64,
    projected_y: f64,
    edge: f64,
}
impl Light {
    fn at(seconds: f64) -> Self {
        let angle = (seconds / 6.0 + 0.09) * std::f64::consts::TAU;
        let (x, y) = (43.0 * angle.cos(), 14.0 * angle.sin());
        let tilt = (-20.0_f64).to_radians();
        let projected_x = x * tilt.cos() - y * tilt.sin();
        let projected_y = x * tilt.sin() + y * tilt.cos();
        Self {
            x,
            y,
            projected_x,
            projected_y,
            edge: projected_y.atan2(projected_x).to_degrees() + 90.0 - 24.0,
        }
    }
    fn ink_style(self, origin: (f64, f64)) -> String {
        format!(
            "--cv-light-x:{:.4}px;--cv-light-y:{:.4}px;--cv-light-edge:{:.5}deg",
            origin.0 + self.projected_x * 0.22,
            origin.1 + self.projected_y * 0.22,
            self.edge
        )
    }
    fn transform(self) -> String {
        format!("translate({:.4} {:.4})", self.x, self.y)
    }
}

// Static lit fallback before the browser measures the actual 11px glyph box.
pub(super) fn initial_ink_style() -> String {
    Light::at(0.21).ink_style((-19.0, 8.525))
}

#[component]
pub(super) fn CassiniOrbit(
    #[props(default)] front: Option<bool>,
    #[props(default = true)] active: bool,
) -> Element {
    let id = use_hook(|| format!("cv-cassini-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
    #[cfg(target_arch = "wasm32")]
    {
        let running =
            use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<animation::Running>)));
        let cleanup = running.clone();
        use_drop(move || {
            cleanup.borrow_mut().take();
        });
        use_effect(use_reactive((&id, &active), move |(id, active)| {
            running.borrow_mut().take();
            if active {
                *running.borrow_mut() = animation::Running::start(&id);
            }
        }));
    }
    let _ = active;
    let planet = front.is_none();
    let class = match front {
        None => "cv-cassini-planet",
        Some(true) => "ui-shell-exec-orbit ui-shell-orbit-front cv-cassini-avatar",
        Some(false) => "ui-shell-exec-orbit ui-shell-orbit-back cv-cassini-avatar",
    };
    let light = Light::at(0.21).transform();
    rsx! {
        document::Stylesheet { href: asset!("/assets/ui-conversation.css") }
        svg { id: id.clone(), class, view_box: if planet { "-50 -36.3636 100 72.7272" } else { "0 0 72 60" },
            "aria-hidden": "true", "focusable": "false",
            defs {
                linearGradient { id: "{id}-body", x1: "0%", y1: "0%", x2: "95%", y2: "72%",
                    stop { offset: "0%", stop_color: "#f1c779" }
                    stop { offset: "46%", stop_color: "#d6a14e" }
                    stop { offset: "100%", stop_color: "#a27035" }
                }
                clipPath { id: "{id}-clip", circle { cx: "0", cy: "0", r: "22.8" } }
                linearGradient { id: "{id}-far", x1: "0%", y1: "0%", x2: "95%", y2: "72%",
                    stop { offset: "0%", stop_color: "#a98b59" }
                    stop { offset: "57%", stop_color: "#79694c" }
                    stop { offset: "100%", stop_color: "#c7a571" }
                }
                linearGradient { id: "{id}-near", x1: "0%", y1: "0%", x2: "95%", y2: "72%",
                    stop { offset: "0%", stop_color: "#b38f5f" }
                    stop { offset: "50%", stop_color: "#d9b67e" }
                    stop { offset: "100%", stop_color: "#cca66e" }
                }
                radialGradient { id: "{id}-light", gradient_units: "userSpaceOnUse", cx: "0", cy: "0", r: "25", gradient_transform: light,
                    stop { offset: "0%", stop_color: "#fff2cd", stop_opacity: "1" }
                    stop { offset: "35%", stop_color: "#ffdc9a", stop_opacity: "0.95" }
                    stop { offset: "70%", stop_color: "#f4c977", stop_opacity: "0.67" }
                    stop { offset: "100%", stop_color: "#f4c977", stop_opacity: "0" }
                }
            }
            // Retain the avatar's existing viewport/layout; map the approved 51px rings into it.
            g { transform: if planet { "" } else { "translate(36 30) scale(0.7058823529411765)" },
                if front != Some(true) { {ring(&id, false, planet)} }
                if planet {
                    circle { cx: "0", cy: "0", r: "22.8", fill: "url(#{id}-body)" }
                    g { clip_path: "url(#{id}-clip)", transform: "rotate(-15)",
                        path { d: "M-25 -9 Q0 -3 25 -9 M-25 -4 Q0 2 25 -4", fill: "none", stroke: "#865e30", stroke_width: "2", opacity: "0.38" }
                    }
                }
                if front != Some(false) { {ring(&id, true, planet)} }
            }
        }
    }
}

fn ring(id: &str, front: bool, planet: bool) -> Element {
    let (arc, gap, side, stroke) = if front {
        (
            "M-47 0 A47 18 0 0 0 47 0 L37 0 A37 10.5 0 0 1 -37 0 Z",
            "M-41.7 0 A41.7 13.3 0 0 0 41.7 0",
            "near",
            "#514637",
        )
    } else {
        (
            "M-47 0 A47 18 0 0 1 47 0 L37 0 A37 10.5 0 0 0 -37 0 Z",
            "M-41.7 0 A41.7 13.3 0 0 1 41.7 0",
            "far",
            "#39362d",
        )
    };
    rsx! { g { transform: "rotate(-20)",
        path { d: arc, fill: "url(#{id}-{side})" }
        path { d: arc, fill: "url(#{id}-light)" }
        path { d: gap, stroke, stroke_width: if planet { "2.1" } else { "1.7" }, fill: "none" }
    } }
}

#[cfg(target_arch = "wasm32")]
mod animation {
    use super::Light;
    use std::{cell::RefCell, rc::Rc};
    use wasm_bindgen::{closure::Closure, JsCast};
    use web_sys::{
        Element, Event, EventTarget, HtmlElement, MediaQueryList, MutationObserver,
        MutationObserverInit, ResizeObserver,
    };

    type Listener = (EventTarget, &'static str, Closure<dyn FnMut(Event)>);
    pub(super) struct Running {
        state: Rc<RefCell<State>>,
        listeners: Vec<Listener>,
        _resize: Closure<dyn FnMut()>,
        _shell_change: Closure<dyn FnMut()>,
    }
    struct State {
        light: Element,
        svg: Element,
        ink: Option<HtmlElement>,
        origin: (f64, f64),
        media: MediaQueryList,
        shell: Option<Element>,
        paused: bool,
        shell_observer: MutationObserver,
        frame: Option<Closure<dyn FnMut(f64)>>,
        request: Option<i32>,
        observer: ResizeObserver,
    }
    impl State {
        fn measure(&mut self) {
            if let Some(ink) = &self.ink {
                let svg = self.svg.get_bounding_client_rect();
                let glyph = ink.get_bounding_client_rect();
                self.origin = (
                    svg.x() + svg.width() / 2.0 - glyph.x(),
                    svg.y() + svg.height() / 2.0 - glyph.y(),
                );
            }
        }
        fn paint(&self, seconds: f64) {
            let light = Light::at(seconds);
            let _ = self
                .light
                .set_attribute("gradientTransform", &light.transform());
            if let Some(ink) = &self.ink {
                let _ = ink.set_attribute("style", &light.ink_style(self.origin));
            }
        }

        fn static_light(&self) -> bool {
            self.media.matches()
                || self.shell.as_ref().is_some_and(|shell| {
                    shell
                        .get_attribute("class")
                        .unwrap_or_default()
                        .split_whitespace()
                        .any(|class| matches!(class, "ui-shell-start" | "ui-shell-reduced"))
                })
        }
        fn schedule(&mut self) {
            let Some(window) = web_sys::window() else {
                return;
            };
            if self.request.is_none() && !self.paused {
                self.request = window
                    .request_animation_frame(self.frame.as_ref().unwrap().as_ref().unchecked_ref())
                    .ok();
            }
        }
        fn refresh(&mut self) {
            self.cancel();
            let static_light = self.static_light();
            self.paused = static_light
                || web_sys::window()
                    .and_then(|w| w.document())
                    .is_none_or(|d| d.hidden());
            let seconds = if static_light {
                0.21
            } else {
                web_sys::window()
                    .and_then(|w| w.performance())
                    .map_or(0.0, |p| p.now() / 1000.0)
            };
            self.paint(seconds);
            self.schedule();
        }
        fn cancel(&mut self) {
            if let (Some(window), Some(id)) = (web_sys::window(), self.request.take()) {
                let _ = window.cancel_animation_frame(id);
            }
        }
    }
    impl Running {
        pub(super) fn start(id: &str) -> Option<Self> {
            let window = web_sys::window()?;
            let document = window.document()?;
            let svg = document.get_element_by_id(id)?;
            let light = document.get_element_by_id(&format!("{id}-light"))?;
            let ink = svg
                .parent_element()
                .and_then(|p| p.parent_element())
                .and_then(|p| p.query_selector(".cv-working-ink").ok().flatten())
                .and_then(|p| p.dyn_into::<HtmlElement>().ok());
            let media = window
                .match_media("(prefers-reduced-motion: reduce)")
                .ok()??;
            // The resize callback and RAF hold only weak references; unmount cancels them.
            let state_slot = Rc::new(RefCell::new(std::rc::Weak::<RefCell<State>>::new()));
            let slot = state_slot.clone();
            let resize = Closure::wrap(Box::new(move || {
                if let Some(state) = slot.borrow().upgrade() {
                    let mut state = state.borrow_mut();
                    state.measure();
                    state.refresh();
                }
            }) as Box<dyn FnMut()>);
            let observer = ResizeObserver::new(resize.as_ref().unchecked_ref()).ok()?;
            let slot = state_slot.clone();
            let shell_change = Closure::wrap(Box::new(move || {
                if let Some(state) = slot.borrow().upgrade() {
                    state.borrow_mut().refresh();
                }
            }) as Box<dyn FnMut()>);
            let shell_observer =
                MutationObserver::new(shell_change.as_ref().unchecked_ref()).ok()?;
            let shell = svg.closest(".ui-shell").ok().flatten();
            let state = Rc::new(RefCell::new(State {
                light,
                svg,
                ink,
                origin: (0.0, 0.0),
                media: media.clone(),
                shell,
                paused: false,
                shell_observer,
                frame: None,
                request: None,
                observer,
            }));
            *state_slot.borrow_mut() = Rc::downgrade(&state);
            let weak = Rc::downgrade(&state);
            state.borrow_mut().frame = Some(Closure::wrap(Box::new(move |time: f64| {
                if let Some(state) = weak.upgrade() {
                    let mut state = state.borrow_mut();
                    state.request = None;
                    // A queued frame may survive cancellation during a media/class change.
                    // Do not overwrite the static lit frame painted by refresh.
                    if !state.paused {
                        state.paint(time / 1000.0);
                    }
                    state.schedule();
                }
            }) as Box<dyn FnMut(f64)>));
            let mut listeners = Vec::new();
            for (target, name) in [
                (document.unchecked_into::<EventTarget>(), "visibilitychange"),
                (media.unchecked_into::<EventTarget>(), "change"),
            ] {
                let weak = Rc::downgrade(&state);
                let callback = Closure::wrap(Box::new(move |_: Event| {
                    if let Some(state) = weak.upgrade() {
                        state.borrow_mut().refresh();
                    }
                }) as Box<dyn FnMut(Event)>);
                let _ = target
                    .add_event_listener_with_callback(name, callback.as_ref().unchecked_ref());
                listeners.push((target, name, callback));
            }
            {
                let mut state = state.borrow_mut();
                if let Some(shell) = &state.shell {
                    let options = MutationObserverInit::new();
                    options.set_attributes(true);
                    options.set_attribute_filter(&js_sys::Array::of1(&"class".into()));
                    let _ = state.shell_observer.observe_with_options(shell, &options);
                }
                state.observer.observe(&state.svg);
                if let Some(ink) = &state.ink {
                    state.observer.observe(ink);
                }
                state.measure();
                state.refresh();
            }
            Some(Self {
                state,
                listeners,
                _resize: resize,
                _shell_change: shell_change,
            })
        }
    }
    impl Drop for Running {
        fn drop(&mut self) {
            let mut state = self.state.borrow_mut();
            state.cancel();
            state.observer.disconnect();
            state.shell_observer.disconnect();
            for (target, name, callback) in &self.listeners {
                let _ = target
                    .remove_event_listener_with_callback(name, callback.as_ref().unchecked_ref());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn light_repeats_after_six_seconds_and_cone_points_radially_outward() {
        for step in 0..120 {
            let time = step as f64 / 20.0;
            let a = Light::at(time);
            let b = Light::at(time + 6.0);
            assert!((a.x - b.x).abs() < 1e-10 && (a.y - b.y).abs() < 1e-10);
            let axis = (a.edge + 24.0 - 90.0).to_radians();
            assert!((axis.cos() * a.projected_y - axis.sin() * a.projected_x).abs() < 1e-10);
            assert!(axis.cos() * a.projected_x + axis.sin() * a.projected_y > 0.0);
        }
    }
    #[test]
    fn reduced_motion_frame_illuminates_the_label_to_the_right() {
        let light = Light::at(0.21);
        assert!(light.projected_x > 0.0);
        assert!((light.edge + 24.0 - 90.0).abs() < 10.0);
    }
}
