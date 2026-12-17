use super::{
    engine::SRCDOC,
    model::{Event as Input, Place, Scene},
    window::random_id,
};
use dioxus::prelude::*;
use serde_json::{json, Value};
use std::{cell::Cell, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{HtmlIFrameElement, MessageChannel, MessageEvent, Window};

#[path = "resources.rs"]
mod resources;

fn frame(id: &str) -> Option<HtmlIFrameElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id(id)?
        .dyn_into()
        .ok()
}

fn init(
    target: &Window,
    scene: &Scene,
    state: &Value,
    placement: &str,
    ports: js_sys::Array,
) -> bool {
    let preview = ports.length() == 0 && matches!(placement, "inline" | "left" | "right");
    let message = json!({"type":"init","preview":preview,"state":state,"source":scene.source,"placement":placement});
    target
        .post_message_with_transfer(&message.to_string().into(), "*", &ports)
        .is_ok()
}

fn start(id: &str, scene: &Scene, state: &Value, place: Place) -> Option<()> {
    let main = frame(id)?.content_window()?;
    if place == Place::Wings {
        let side = frame(&format!("{id}-side"))?.content_window()?;
        let channel = MessageChannel::new().ok()?;
        init(
            &side,
            scene,
            state,
            "right",
            js_sys::Array::of1(&channel.port2()),
        )
        .then_some(())?;
        init(
            &main,
            scene,
            state,
            "left",
            js_sys::Array::of1(&channel.port1()),
        )
        .then_some(())
    } else {
        init(&main, scene, state, place.name(), js_sys::Array::new()).then_some(())
    }
}

struct Bridge(Closure<dyn FnMut(MessageEvent)>);
impl Drop for Bridge {
    fn drop(&mut self) {
        if let Some(w) = web_sys::window() {
            let _ =
                w.remove_event_listener_with_callback("message", self.0.as_ref().unchecked_ref());
        }
    }
}

#[component]
pub(super) fn Frames(
    scene: ReadSignal<Scene>,
    state: ReadSignal<Value>,
    place: Place,
    network: bool,
    on_event: EventHandler<Input>,
    on_preview: EventHandler<web_sys::ImageBitmap>,
) -> Element {
    let id = use_hook(random_id);
    let main = id.clone();
    let side = format!("{id}-side");
    let ready = use_hook(|| Rc::new(Cell::new(0u8)));
    let connected = ready.clone();
    let _listener = use_hook(move || {
        let expected = if place == Place::Wings { 3 } else { 1 };
        let program = scene.peek().clone();
        let reads = network.then(resources::Reads::new).flatten();
        let listener = Closure::<dyn FnMut(MessageEvent)>::new(move |msg: MessageEvent| {
            if msg.origin() != "null" {
                return;
            }
            let Some(source) = msg.source() else {
                return;
            };
            let matches = |id: &str| {
                frame(id)
                    .and_then(|el| el.content_window())
                    .is_some_and(|w| wasm_bindgen::JsValue::from(w) == *source)
            };
            let bit = if matches(&main) {
                1
            } else if place == Place::Wings && matches(&side) {
                2
            } else {
                return;
            };
            if let Ok(image) = msg.data().dyn_into::<web_sys::ImageBitmap>() {
                if bit == 1
                    && ready.get() == expected
                    && (1..=1024).contains(&image.width())
                    && (1..=1024).contains(&image.height())
                {
                    on_preview.call(image);
                } else {
                    image.close();
                }
                return;
            }
            let Some(raw) = msg.data().as_string() else {
                return;
            };
            if let Ok(reply) = msg.ports().get(0).dyn_into::<web_sys::MessagePort>() {
                if bit == 1 && ready.get() == expected {
                    resources::respond(reads.as_ref(), &program, &raw, reply);
                }
                return;
            }
            let Some(event) = Input::parse(&raw) else {
                return;
            };
            if let Input::Wheel { mode, delta } = event {
                if let Some(frame) = frame(&main) {
                    super::wheel::from_frame(&frame, mode, delta);
                }
            } else if event == Input::Ready {
                if ready.get() == expected {
                    return;
                }
                ready.set(ready.get() | bit);
                if ready.get() == expected && start(&main, &program, &state.peek(), place).is_none()
                {
                    on_event.call(Input::Error {
                        message: "Could not connect to studio".into(),
                    });
                }
            } else if bit == 1 || matches!(event, Input::Error { .. } | Input::Escape) {
                on_event.call(event);
            }
        });
        let _ = web_sys::window()
            .unwrap()
            .add_event_listener_with_callback("message", listener.as_ref().unchecked_ref());
        Rc::new(Bridge(listener))
    });
    use_future(move || {
        let connected = connected.clone();
        async move {
            gloo_timers::future::TimeoutFuture::new(8000).await;
            if connected.get() != if place == Place::Wings { 3 } else { 1 } {
                on_event.call(Input::Error {
                    message: "Studio failed to connect".into(),
                });
            }
        }
    });
    rsx! {
        Surface{id:id.clone(),title:scene.read().title.clone()}
        if place==Place::Wings {Surface{id:format!("{id}-side"),title:format!("{} · Controls",scene.read().title)}}
    }
}

#[component]
fn Surface(id: String, title: String) -> Element {
    let target = id.clone();
    rsx! {
        iframe{id,title,class:"scene-surface","sandbox":"allow-scripts",referrerpolicy:"no-referrer",
            onmounted:move |_|if let Some(el)=frame(&target){el.set_srcdoc(SRCDOC);}
        }
    }
}
