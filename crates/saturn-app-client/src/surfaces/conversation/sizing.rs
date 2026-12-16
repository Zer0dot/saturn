//! Controlled composer sizing. The adapter owns per-conversation manual height;
//! the browser only measures content/viewport and tracks one bounded drag.
#[cfg(target_arch = "wasm32")]
use super::scroll::element;
use dioxus::prelude::*;

#[cfg(any(target_arch = "wasm32", test))]
pub(super) const MIN_HEIGHT: f64 = 24.0;
#[cfg(any(target_arch = "wasm32", test))]
pub(super) const MAX_HEIGHT: f64 = 360.0;

#[cfg(any(target_arch = "wasm32", test))]
pub(super) fn bounded(height: f64, viewport: f64) -> f64 {
    let maximum = (viewport * 0.45).clamp(MIN_HEIGHT, MAX_HEIGHT);
    if height.is_finite() {
        height.clamp(MIN_HEIGHT, maximum)
    } else {
        MIN_HEIGHT
    }
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, PartialEq)]
enum Height {
    Css,
    Content,
    Manual(f64),
}

#[cfg(any(target_arch = "wasm32", test))]
fn height(empty: bool, manual: Option<f64>) -> Height {
    match manual {
        Some(height) => Height::Manual(height),
        None if empty => Height::Css,
        None => Height::Content,
    }
}

#[derive(Clone, Default)]
pub(super) struct Sizing {
    #[cfg(target_arch = "wasm32")]
    memory: std::rc::Rc<std::cell::RefCell<Memory>>,
}

pub(super) fn use_sizing(
    input: String,
    owner: String,
    text: String,
    manual: Option<f64>,
    locked: bool,
    on_intent: EventHandler<super::ComposerIntent>,
) -> Sizing {
    let sizing = use_hook(Sizing::default);
    #[cfg(target_arch = "wasm32")]
    {
        let mut memory = sizing.memory.borrow_mut();
        if memory.owner != owner || locked {
            memory.drag = None;
        }
        memory.owner = owner.clone();
        memory.input = input;
        memory.manual = manual;
        memory.empty = text.is_empty();
        memory.locked = locked;
        memory.on_intent = Some(on_intent);
    }
    let effect_sizing = sizing.clone();
    use_effect(use_reactive((&text, &manual, &owner), move |_| {
        effect_sizing.apply();
    }));
    #[cfg(target_arch = "wasm32")]
    let _listeners = use_hook({
        let sizing = sizing.clone();
        move || std::rc::Rc::new(Listeners::new(sizing))
    });
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (input, owner, locked, on_intent);
    sizing
}

// WebKit can briefly drop the trailing empty line during Backspace,
// clamping the transcript before the textarea returns to its original size.
// Hold only the wrapper at the last settled height; the textarea remains
// free to shrink and reports real line removals before paint.
pub(super) fn resized(input: &str) {
    #[cfg(target_arch = "wasm32")]
    if let Some(textarea) = element(input) {
        use wasm_bindgen::JsCast;
        if let Some(wrapper) = textarea
            .parent_element()
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        {
            let height = textarea.get_bounding_client_rect().height().ceil();
            let _ = wrapper
                .style()
                .set_property("--cv-input-height", &format!("{height}px"));
        }
    }
    super::commands::sync_scroll(input);
}

impl Sizing {
    pub fn start(&self, y: f64) {
        #[cfg(target_arch = "wasm32")]
        {
            let mut memory = self.memory.borrow_mut();
            if memory.locked {
                return;
            }
            if let Some(element) = element(&memory.input) {
                memory.drag = Some((y, f64::from(element.offset_height())));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = y;
    }
    pub fn keyboard(&self, key: &Key) -> bool {
        let delta = match key {
            Key::ArrowUp => 24.0,
            Key::ArrowDown => -24.0,
            _ => return false,
        };
        #[cfg(target_arch = "wasm32")]
        {
            let memory = self.memory.borrow();
            if memory.locked {
                return false;
            }
            if let (Some(element), Some(on_intent)) = (element(&memory.input), memory.on_intent) {
                on_intent.call(super::ComposerIntent::SetHeight(Some(bounded(
                    f64::from(element.offset_height()) + delta,
                    viewport(),
                ))));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = delta;
        true
    }
    fn apply(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let memory = self.memory.borrow();
            let Some(element) = element(&memory.input) else {
                return;
            };
            let style = element.style();
            let mode = height(memory.empty, memory.manual);
            // Native content sizing tracks wrapping, font loads and available width
            // without cloning the draft and forcing layout on every keystroke.
            // The composer CSS already sets the responsive min/max-height.
            if mode == Height::Content {
                if style.get_property_value("field-sizing").as_deref() == Ok("content") {
                    return;
                }
                let _ = style.set_property("field-sizing", "content");
                // Unsupported CSS properties are silently ignored by setProperty.
                if style.get_property_value("field-sizing").as_deref() == Ok("content") {
                    let _ = style.set_property("height", "auto");
                    super::commands::sync_scroll(&memory.input);
                    return;
                }
            } else {
                let _ = style.remove_property("field-sizing");
            }
            let height = match mode {
                Height::Css => {
                    // Empty inputs follow loaded responsive CSS, not early font metrics.
                    let _ = style.remove_property("height");
                    return;
                }
                Height::Manual(height) => height,
                Height::Content => {
                    let Some(height) = content_height(&element) else {
                        return;
                    };
                    height
                }
            };
            let _ = style.set_property("height", &format!("{}px", bounded(height, viewport())));
            super::commands::sync_scroll(&memory.input);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn content_height(element: &web_sys::HtmlElement) -> Option<f64> {
    use wasm_bindgen::JsCast;
    let input = element.dyn_ref::<web_sys::HtmlTextAreaElement>()?;
    let probe = element
        .clone_node_with_deep(true)
        .ok()?
        .dyn_into::<web_sys::HtmlTextAreaElement>()
        .ok()?;
    probe.remove_attribute("id").ok()?;
    probe.set_tab_index(-1);
    probe.set_value(&input.value());
    let style = probe.style();
    // Measure outside layout so autosizing never clamps the history scrollport.
    style.set_property("position", "fixed").ok()?;
    style.set_property("visibility", "hidden").ok()?;
    style.set_property("top", "0").ok()?;
    style.set_property("left", "0").ok()?;
    style.set_property("height", "0").ok()?;
    style.set_property("overflow", "hidden").ok()?;
    style
        .set_property(
            "width",
            &format!("{}px", element.get_bounding_client_rect().width()),
        )
        .ok()?;
    element.parent_element()?.append_child(&probe).ok()?;
    let height = f64::from(probe.scroll_height());
    probe.remove();
    Some(height)
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
struct Memory {
    input: String,
    owner: String,
    manual: Option<f64>,
    empty: bool,
    locked: bool,
    drag: Option<(f64, f64)>,
    on_intent: Option<EventHandler<super::ComposerIntent>>,
}
#[cfg(target_arch = "wasm32")]
fn viewport() -> f64 {
    web_sys::window()
        .and_then(|window| window.inner_height().ok()?.as_f64())
        .unwrap_or(800.0)
}
#[cfg(target_arch = "wasm32")]
type BrowserListener = (
    &'static str,
    wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
);
#[cfg(target_arch = "wasm32")]
struct Listeners(Vec<BrowserListener>);
#[cfg(target_arch = "wasm32")]
impl Listeners {
    fn new(sizing: Sizing) -> Self {
        use wasm_bindgen::JsCast;
        let mut listeners = Vec::new();
        for name in ["mousemove", "mouseup", "resize"] {
            let sizing = sizing.clone();
            let callback = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::Event)>::new(
                move |event: web_sys::Event| {
                    if name == "resize" {
                        sizing.apply();
                        return;
                    }
                    if name == "mouseup" {
                        sizing.memory.borrow_mut().drag = None;
                        return;
                    }
                    let change = {
                        let memory = sizing.memory.borrow();
                        if memory.locked {
                            return;
                        }
                        let Some((start_y, height)) = memory.drag else {
                            return;
                        };
                        let Some(mouse) = event.dyn_ref::<web_sys::MouseEvent>() else {
                            return;
                        };
                        memory.on_intent.map(|on_intent| {
                            (
                                on_intent,
                                bounded(height + start_y - f64::from(mouse.client_y()), viewport()),
                            )
                        })
                    };
                    if let Some((on_intent, height)) = change {
                        on_intent.call(super::ComposerIntent::SetHeight(Some(height)));
                    }
                },
            );
            if let Some(window) = web_sys::window() {
                let _ = window
                    .add_event_listener_with_callback(name, callback.as_ref().unchecked_ref());
            }
            listeners.push((name, callback));
        }
        Self(listeners)
    }
}
#[cfg(target_arch = "wasm32")]
impl Drop for Listeners {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        if let Some(window) = web_sys::window() {
            for (name, callback) in &self.0 {
                let _ = window
                    .remove_event_listener_with_callback(name, callback.as_ref().unchecked_ref());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_auto_inputs_rely_on_css_while_typed_and_manual_inputs_keep_their_pipeline() {
        assert_eq!(height(true, None), Height::Css);
        assert_eq!(height(false, None), Height::Content);
        assert_eq!(height(true, Some(144.0)), Height::Manual(144.0));
        assert_eq!(height(false, Some(144.0)), Height::Manual(144.0));
    }

    #[test]
    fn content_and_manual_heights_share_finite_responsive_bounds() {
        assert_eq!(bounded(1000.0, 900.0), 360.0);
        assert_eq!(bounded(1000.0, 400.0), 180.0);
        assert_eq!(bounded(0.0, 400.0), MIN_HEIGHT);
        assert_eq!(bounded(f64::NAN, 900.0), MIN_HEIGHT);
        assert_eq!(bounded(120.0, 900.0), 120.0);
    }
}
