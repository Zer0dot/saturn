use dioxus::prelude::*;
use std::{cell::Cell, rc::Rc};

/// Renders `body` once and fails if it panicked: Dioxus catches component
/// panics, so a bare `VirtualDom` passes even when an assertion inside fails.
pub fn check_component(body: fn() -> Element) {
    type Props = (fn() -> Element, Rc<Cell<bool>>);
    fn root((body, finished): Props) -> Element {
        let element = body();
        finished.set(true);
        element
    }
    let finished = Rc::new(Cell::new(false));
    VirtualDom::new_with_props(root, (body, finished.clone())).rebuild_in_place();
    assert!(finished.get(), "the component panicked; see above");
}
