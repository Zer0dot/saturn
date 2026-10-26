mod model;
use dioxus::prelude::*;
use model::Edges;

#[component]
pub(super) fn ScrollBoundary(
    id: String,
    class: String,
    viewport_class: String,
    #[props(default)] hidden: bool,
    #[props(default = true)] open: bool,
    children: Element,
) -> Element {
    let edges = use_signal(Edges::default);
    let viewport_id = format!("{id}-viewport");
    #[cfg(target_arch = "wasm32")]
    {
        let observer = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<EdgeObserver>)));
        use_effect(use_reactive!(|viewport_id| {
            *observer.borrow_mut() = EdgeObserver::new(&viewport_id, edges);
        }));
    }
    let scroll_id = viewport_id.clone();
    rsx! {
        div { id, class: "ui-shell-scroll-boundary {class}", hidden,
            "data-fade-top": edges().top.to_string(), "data-fade-bottom": edges().bottom.to_string(),
            "data-open": open.to_string(), inert: (!open).then_some("true"),
            div { id: viewport_id, class: viewport_class, onscroll: move |_| update(&scroll_id, edges),
                div { class: "ui-shell-scroll-content", {children} }
            }
        }
    }
}

fn update(id: &str, edges: Signal<Edges>) {
    #[cfg(target_arch = "wasm32")]
    if let Some(element) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        let measured = Edges::measured(
            f64::from(element.scroll_top()),
            f64::from(element.client_height()),
            f64::from(element.scroll_height()),
        );
        let mut edges = edges;
        if let Ok(mut current) = edges.try_write() {
            if *current != measured {
                *current = measured;
            }
        };
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (id, edges);
}

#[cfg(target_arch = "wasm32")]
struct EdgeObserver {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

#[cfg(target_arch = "wasm32")]
impl EdgeObserver {
    fn new(id: &str, edges: Signal<Edges>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()?.document()?.get_element_by_id(id)?;
        let content = element.first_element_child()?;
        update(id, edges);
        let id = id.to_owned();
        let callback = wasm_bindgen::closure::Closure::new(
            move |_: js_sys::Array, _: web_sys::ResizeObserver| update(&id, edges),
        );
        let observer = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        observer.observe(&element);
        observer.observe(&content);
        Some(Self {
            observer,
            _callback: callback,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for EdgeObserver {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}
