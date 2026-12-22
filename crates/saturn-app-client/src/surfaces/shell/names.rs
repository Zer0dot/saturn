use crate::dom;
use dioxus::prelude::*;
use wasm_bindgen::JsCast;

#[component]
pub(super) fn AgentName(
    id: String,
    name: String,
    #[props(default)] detail: bool,
    #[props(default)] class: String,
) -> Element {
    let overflow = use_signal(|| false);
    dom::use_resize_watch((id.clone(), name.clone()), move |(id, _)| {
        watch(id, overflow)
    });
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

fn clipped(available: f64, content: f64) -> bool {
    available > 0. && content > available + 0.5
}

fn watch(id: &str, overflow: Signal<bool>) -> Option<dom::ResizeWatch> {
    let element = dom::by_id(id)?;
    let copy = element.first_element_child()?;
    // Each delivery includes only the boxes that changed. Use its measurements
    // rather than forcing layout between individual label updates.
    let label = element.clone();
    let (mut available, mut content) = (0., 0.);
    dom::ResizeWatch::new(&[&element, &copy], move |entries| {
        for entry in entries.iter() {
            let entry: web_sys::ResizeObserverEntry = entry.unchecked_into();
            let width = entry.content_rect().width();
            if entry.target() == label {
                available = width;
            } else {
                content = width;
            }
        }
        dom::set_if_changed(overflow, clipped(available, content));
    })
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

    fn render(root: fn() -> Element) -> String {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn full_name_remains_text_without_truncation_or_extra_accessible_label() {
        let html = render(|| {
            rsx! { AgentName { id: "name-test", name: "A complete and deliberately long agent name" } }
        });
        assert!(html.contains("A complete and deliberately long agent name"));
        assert!(html.contains("data-overflow=\"false\""));
        assert!(html.contains("ui-shell-agent-name-copy"));
        assert!(!html.contains("aria-label"));
    }
    #[test]
    fn secondary_labels_keep_full_text_without_strong_emphasis_or_ellipsis() {
        let html = render(|| {
            rsx! { AgentName { id: "role-test", name: "A complete long role and request detail", detail: true, class: "ui-shell-favorite-role" } }
        });
        assert!(html.contains("A complete long role and request detail"));
        assert!(html.contains("ui-shell-favorite-role"));
        assert!(!html.contains("<strong"));
        assert!(!html.contains('…'));
    }
}
