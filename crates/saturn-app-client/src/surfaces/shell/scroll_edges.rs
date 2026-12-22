use crate::dom;
use dioxus::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Edges {
    top: bool,
    bottom: bool,
}

impl Edges {
    fn measured(top: f64, visible: f64, content: f64) -> Self {
        let overflow = visible > 0. && content > visible + 0.5;
        Self {
            top: overflow && top > 0.5,
            bottom: overflow && top + visible < content - 0.5,
        }
    }
}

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
    dom::use_resize_watch(viewport_id.clone(), move |id| {
        let element = dom::by_id(id)?;
        let content = element.first_element_child()?;
        update(id, edges);
        let id = id.clone();
        dom::ResizeWatch::new(&[&element, &content], move |_| update(&id, edges))
    });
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
    if let Some(element) = dom::by_id(id) {
        let measured = Edges::measured(
            f64::from(element.scroll_top()),
            f64::from(element.client_height()),
            f64::from(element.scroll_height()),
        );
        dom::set_if_changed(edges, measured);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fades_only_the_actual_overflow_boundary() {
        let (none, top, bottom, both) = (
            Edges::default(),
            Edges {
                top: true,
                bottom: false,
            },
            Edges {
                top: false,
                bottom: true,
            },
            Edges {
                top: true,
                bottom: true,
            },
        );
        for (scroll, visible, content, expected) in [
            (0., 96., 300., bottom),
            (30., 96., 300., both),
            (204., 96., 300., top),
            (400., 96., 300., top),
            (0., 96., 96., none),
            (0., 96., 48., none),
            (0., 0., 300., none),
            (0., 300., 300., none),
            (0., 96., 96.25, none),
            (0.25, 96., 300., bottom),
            (203.75, 96., 300., top),
        ] {
            assert_eq!(
                Edges::measured(scroll, visible, content),
                expected,
                "{scroll} {visible} {content}"
            );
        }
    }
}
