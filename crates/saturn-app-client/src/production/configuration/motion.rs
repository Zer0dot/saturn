use dioxus::prelude::*;

pub fn use_reduced_motion() -> bool {
    let mut reduced = use_signal(|| false);
    use_hook(move || {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::{JsCast, JsValue};
            let window = web_sys::window()?;
            let window: &JsValue = window.as_ref();
            let function = js_sys::Reflect::get(window, &JsValue::from_str("matchMedia")).ok()?;
            let function = function.dyn_ref::<js_sys::Function>()?;
            let media = function
                .call1(
                    window,
                    &JsValue::from_str("(prefers-reduced-motion: reduce)"),
                )
                .ok()?;
            let matches = js_sys::Reflect::get(&media, &JsValue::from_str("matches"))
                .ok()?
                .as_bool()?;
            reduced.set(matches);
            let target = media.dyn_into::<web_sys::EventTarget>().ok()?;
            let listener = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::Event)>::new(
                move |event: web_sys::Event| {
                    if let Some(matches) =
                        js_sys::Reflect::get(event.as_ref(), &JsValue::from_str("matches"))
                            .ok()
                            .and_then(|value| value.as_bool())
                    {
                        reduced.set(matches);
                    }
                },
            );
            target
                .add_event_listener_with_callback("change", listener.as_ref().unchecked_ref())
                .ok()?;
            Some(std::rc::Rc::new(MotionListener { target, listener }))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = &mut reduced;
            None::<()>
        }
    });
    reduced()
}

#[cfg(target_arch = "wasm32")]
struct MotionListener {
    target: web_sys::EventTarget,
    listener: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for MotionListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        let _ = self
            .target
            .remove_event_listener_with_callback("change", self.listener.as_ref().unchecked_ref());
    }
}
