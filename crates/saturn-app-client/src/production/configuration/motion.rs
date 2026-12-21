use dioxus::prelude::*;

pub fn use_reduced_motion() -> bool {
    let mut reduced = use_signal(|| false);
    use_hook(move || {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::{closure::Closure, JsCast};
            let media = web_sys::window()?
                .match_media("(prefers-reduced-motion: reduce)")
                .ok()??;
            reduced.set(media.matches());
            let query = media.clone();
            let listener = Closure::<dyn FnMut()>::new(move || reduced.set(query.matches()));
            media
                .add_event_listener_with_callback("change", listener.as_ref().unchecked_ref())
                .ok()?;
            Some(std::rc::Rc::new(MotionListener { media, listener }))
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
    media: web_sys::MediaQueryList,
    listener: wasm_bindgen::closure::Closure<dyn FnMut()>,
}

#[cfg(target_arch = "wasm32")]
impl Drop for MotionListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        let _ = self
            .media
            .remove_event_listener_with_callback("change", self.listener.as_ref().unchecked_ref());
    }
}
