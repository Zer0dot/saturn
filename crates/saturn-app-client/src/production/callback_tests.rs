//! The hook contract used by persistent adapter callbacks: replace captures,
//! retain the handle, and validate action identity rather than a saved closure.
use dioxus::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

#[derive(Default)]
struct Counts {
    created: Cell<usize>,
    dropped: Cell<usize>,
}
struct Capture {
    revision: usize,
    counts: Rc<Counts>,
}
impl Capture {
    fn admit(&self, expected: usize) -> Option<usize> {
        (self.revision == expected).then_some(self.revision)
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.counts.dropped.set(self.counts.dropped.get() + 1);
    }
}
thread_local! {
    static COUNTS: RefCell<Rc<Counts>> = RefCell::new(Rc::default());
    static REVISION: Cell<usize> = const { Cell::new(0) };
    static HANDLER: Cell<Option<Callback<usize, Option<usize>>>> = const { Cell::new(None) };
}
fn replacement_root() -> Element {
    let counts = COUNTS.with(|counts| counts.borrow().clone());
    counts.created.set(counts.created.get() + 1);
    let capture = Capture {
        revision: REVISION.with(Cell::get),
        counts,
    };
    let callback = use_callback(move |expected_session| capture.admit(expected_session));
    HANDLER.with(|handler| handler.set(Some(callback)));
    rsx! {}
}

#[test]
fn callback_retention_replacements_are_bounded_current_and_drop_on_unmount() {
    let counts = Rc::new(Counts::default());
    COUNTS.with(|slot| *slot.borrow_mut() = counts.clone());
    REVISION.with(|revision| revision.set(0));
    let mut dom = VirtualDom::new(replacement_root);
    dom.rebuild_in_place();
    let first = HANDLER.with(Cell::get).unwrap();
    assert_eq!(first.call(0), Some(0));
    for revision in 1..=1_000 {
        REVISION.with(|current| current.set(revision));
        dom.mark_dirty(ScopeId::APP);
        dom.render_immediate_to_vec();
        assert_eq!(HANDLER.with(Cell::get), Some(first));
        assert_eq!(first.call(revision), Some(revision));
        assert_eq!(
            first.call(revision - 1),
            None,
            "old session/action rejected"
        );
        assert_eq!(counts.created.get() - counts.dropped.get(), 1);
    }
    assert_eq!(counts.created.get(), 1_001);
    drop(dom);
    assert_eq!(counts.dropped.get(), counts.created.get());
    HANDLER.with(|slot| slot.set(None));
}
