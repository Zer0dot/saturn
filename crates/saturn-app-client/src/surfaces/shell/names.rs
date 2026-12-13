use dioxus::prelude::*;

#[component]
pub(super) fn AgentName(
    id: String,
    name: String,
    #[props(default)] detail: bool,
    #[props(default)] class: String,
) -> Element {
    let overflow = use_signal(|| false);
    #[cfg(target_arch = "wasm32")]
    {
        let observer = use_hook(|| std::rc::Rc::new(std::cell::RefCell::new(None::<NameObserver>)));
        use_effect(use_reactive((&id, &name), move |(id, _)| {
            *observer.borrow_mut() = NameObserver::new(&id, overflow);
        }));
    }
    rsx! {
        if detail {
            span { id, class: "ui-shell-fading-label {class}", "data-overflow": overflow().to_string(),
                span { class: "ui-shell-agent-name-copy", "{name}" }
            }
        } else {
            strong { id, class: "ui-shell-agent-name ui-shell-fading-label {class}", "data-overflow": overflow().to_string(),
                span { class: "ui-shell-agent-name-copy", "{name}" }
            }
        }
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn clipped(available: f64, content: f64) -> bool {
    available > 0. && content > available + 0.5
}

#[cfg(target_arch = "wasm32")]
struct NameObserver {
    observer: web_sys::ResizeObserver,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

#[cfg(target_arch = "wasm32")]
impl NameObserver {
    fn new(id: &str, overflow: Signal<bool>) -> Option<Self> {
        use wasm_bindgen::JsCast;
        let element = web_sys::window()?.document()?.get_element_by_id(id)?;
        let copy = element.first_element_child()?;
        // Each delivery includes only the boxes that changed. Use its measurements
        // rather than forcing layout between individual label updates.
        let label = element.clone();
        let (mut available, mut content) = (0., 0.);
        let mut overflow = overflow;
        let callback = wasm_bindgen::closure::Closure::new(
            move |entries: js_sys::Array, _: web_sys::ResizeObserver| {
                for entry in entries.iter() {
                    let entry: web_sys::ResizeObserverEntry = entry.unchecked_into();
                    let width = entry.content_rect().width();
                    if entry.target() == label {
                        available = width;
                    } else {
                        content = width;
                    }
                }
                let next = clipped(available, content);
                if overflow.try_peek().is_ok_and(|current| *current != next) {
                    if let Ok(mut value) = overflow.try_write() {
                        *value = next;
                    }
                }
            },
        );
        let observer = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        observer.observe(&element);
        observer.observe(&copy);
        Some(Self {
            observer,
            _callback: callback,
        })
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for NameObserver {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_only_when_visible_text_overflows_including_after_resize_or_rename() {
        assert!(!clipped(140., 40.));
        assert!(!clipped(140., 140.));
        assert!(!clipped(140., 140.25));
        assert!(clipped(140., 433.));
        assert!(!clipped(480., 433.));
        assert!(!clipped(0., 433.));
    }

    #[test]
    fn full_name_remains_text_without_truncation_or_extra_accessible_label() {
        fn root() -> Element {
            rsx! { AgentName { id: "name-test", name: "A complete and deliberately long agent name" } }
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("A complete and deliberately long agent name"));
        assert!(html.contains("data-overflow=\"false\""));
        assert!(html.contains("ui-shell-agent-name-copy"));
        assert!(!html.contains("aria-label"));
    }
    #[test]
    fn secondary_labels_keep_full_text_without_strong_emphasis_or_ellipsis() {
        fn root() -> Element {
            rsx! { AgentName { id: "role-test", name: "A complete long role and request detail", detail: true, class: "ui-shell-favorite-role" } }
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("A complete long role and request detail"));
        assert!(html.contains("ui-shell-favorite-role"));
        assert!(!html.contains("<strong"));
        assert!(!html.contains('…'));
    }
}
