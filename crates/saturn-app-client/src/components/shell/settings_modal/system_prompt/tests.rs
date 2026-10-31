use super::*;
use dioxus::dioxus_core::NoOpMutations;
use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    task::{Poll, Waker},
};

#[derive(Default)]
struct Request {
    fetches: usize,
    response: Option<Result<Option<String>, String>>,
    waker: Option<Waker>,
    saves: Vec<String>,
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static REQUEST: RefCell<Request> = RefCell::new(Request::default());
    static EDIT: Cell<Option<EventHandler<String>>> = const { Cell::new(None) };
    static SAVE: Cell<Option<EventHandler<()>>> = const { Cell::new(None) };
    static CLOSES: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn capture(edit: EventHandler<String>, save: EventHandler<()>) {
    EDIT.with(|slot| slot.set(Some(edit)));
    SAVE.with(|slot| slot.set(Some(save)));
}

pub(super) mod request_api {
    use super::*;

    pub async fn fetch_system_prompt() -> Result<Option<String>, String> {
        if !ACTIVE.with(Cell::get) {
            return crate::net::api::fetch_system_prompt().await;
        }
        REQUEST.with(|request| request.borrow_mut().fetches += 1);
        poll_fn(|cx| {
            REQUEST.with(|request| {
                let mut request = request.borrow_mut();
                if let Some(response) = request.response.take() {
                    Poll::Ready(response)
                } else {
                    request.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
        })
        .await
    }

    pub async fn set_system_prompt(value: &str) -> Result<(), String> {
        if !ACTIVE.with(Cell::get) {
            return crate::net::api::set_system_prompt(value).await;
        }
        REQUEST.with(|request| request.borrow_mut().saves.push(value.to_string()));
        Ok(())
    }
}

fn root() -> Element {
    ACTIVE.with(|active| active.set(true));
    use_drop(|| ACTIVE.with(|active| active.set(false)));
    use_context_provider(|| Signal::new(ToastState::default()));
    rsx! {
        SystemPromptSection {
            on_close: move |_| CLOSES.with(|count| count.set(count.get() + 1)),
        }
    }
}

fn start() -> VirtualDom {
    REQUEST.with(|request| *request.borrow_mut() = Request::default());
    CLOSES.with(|count| count.set(0));
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dom.render_immediate(&mut NoOpMutations);
    REQUEST.with(|request| assert_eq!(request.borrow().fetches, 1));
    dom
}

fn edit(dom: &VirtualDom, value: &str) {
    dom.in_runtime(|| EDIT.with(|slot| slot.get().unwrap().call(value.to_string())));
}

fn save(dom: &mut VirtualDom) {
    dom.in_runtime(|| SAVE.with(|slot| slot.get().unwrap().call(())));
    dom.render_immediate(&mut NoOpMutations);
}

fn respond(dom: &mut VirtualDom, response: Result<Option<String>, String>) {
    let waker = REQUEST.with(|request| {
        let mut request = request.borrow_mut();
        request.response = Some(response);
        request.waker.take().unwrap()
    });
    waker.wake();
    dom.render_immediate(&mut NoOpMutations);
}

#[test]
fn deferred_hydration_blocks_placeholder_save_and_never_overwrites_admitted_edits() {
    let mut dom = start();
    assert!(dioxus_ssr::render(&dom).contains("<fieldset disabled"));
    edit(&dom, "premature edit");
    save(&mut dom);
    REQUEST.with(|request| assert!(request.borrow().saves.is_empty()));

    respond(&mut dom, Ok(Some("stored instructions".into())));
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("stored instructions"));
    assert!(!html.contains("premature edit"));
    assert!(!html.contains("<fieldset disabled"));

    edit(&dom, "admitted edit");
    dom.render_immediate(&mut NoOpMutations);
    dom.render_immediate(&mut NoOpMutations);
    assert!(dioxus_ssr::render(&dom).contains("admitted edit"));
    save(&mut dom);
    REQUEST.with(|request| {
        let request = request.borrow();
        assert_eq!(request.fetches, 1);
        assert_eq!(request.saves, ["admitted edit"]);
    });
    CLOSES.with(|count| assert_eq!(count.get(), 1));
}

#[test]
fn failed_hydration_keeps_edit_and_save_admission_closed() {
    let mut dom = start();
    respond(&mut dom, Err("network unavailable".into()));
    edit(&dom, "unhydrated replacement");
    save(&mut dom);
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("network unavailable"));
    assert!(html.contains("<fieldset disabled"));
    assert!(!html.contains("unhydrated replacement"));
    REQUEST.with(|request| {
        let request = request.borrow();
        assert_eq!(request.fetches, 1);
        assert!(request.saves.is_empty());
    });
    CLOSES.with(|count| assert_eq!(count.get(), 0));
}

#[test]
fn successfully_hydrated_instructions_can_be_intentionally_cleared() {
    let mut dom = start();
    respond(&mut dom, Ok(Some("stored instructions".into())));
    edit(&dom, "");
    save(&mut dom);
    REQUEST.with(|request| assert_eq!(request.borrow().saves, [""]));
}

#[test]
fn absent_instructions_are_a_successfully_hydrated_empty_value() {
    let mut dom = start();
    respond(&mut dom, Ok(None));
    save(&mut dom);
    REQUEST.with(|request| assert_eq!(request.borrow().saves, [""]));
}
