use super::*;
use crate::models::HistorySyncResponse;
use dioxus::dioxus_core::NoOpMutations;
use std::cell::{Cell, RefCell};

#[derive(Clone, Copy)]
struct Inputs {
    view: Signal<View>,
    selected: Signal<String>,
    raw: Signal<StreamingState>,
    stream: Signal<HistoryStreamState>,
    visible: Signal<Option<String>>,
    handoff: Signal<super::super::handoff::Handoff>,
    actions: Actions,
    display: Memo<ConversationDisplay>,
}
thread_local! {
 pub(super) static TRANSCRIPTS: Cell<usize> = const { Cell::new(0) };
 static INJECT: Cell<bool> = const { Cell::new(false) };
 static OBSERVED: Cell<bool> = const { Cell::new(false) };
 static INPUT: RefCell<Option<Inputs>> = const {RefCell::new(None)};
 static PROJECT: Cell<usize> = const {Cell::new(0)};
}
fn root() -> Element {
    let asks = super::super::asks::ask_view_tests::use_fixture();
    let actions = asks.actions;
    let view = use_signal(View::default);
    let choice = use_signal(String::new);
    let selected = use_memo(move || choice.read().clone());
    let identity = use_memo(move || (view.read().id.clone(), String::new(), "u".into()));
    let mut raw = use_signal(StreamingState::default);
    let stream = actions.history;
    let visible = use_signal(|| None);
    let handoff = use_signal(Default::default);
    let canonical_inputs = use_canonical_inputs(view, identity);
    let canonical = use_memo(move || {
        PROJECT.with(|n| n.set(n.get() + 1));
        canonical_inputs.read().project()
    });
    let history = History {
        view,
        selected,
        identity,
        canonical_inputs,
        canonical,
        live: use_selected_stream(identity, raw, stream),
        handoff,
        actions,
        stream,
        sync: Repair::fixture(actions.user),
        inbox_stream: actions.inbox,
        retry: use_signal(Default::default),
        files: use_signal(Default::default),
    };
    // Change only the raw stream inside render, before Dioxus drains memo tasks.
    let inject = INJECT.with(|s| s.replace(false));
    if inject {
        raw.write().reasoning.insert("A".into(), "fresh".into());
    }
    let (display, _) = use_display(history, asks, visible);
    INPUT.with(|s| {
        *s.borrow_mut() = Some(Inputs {
            view,
            selected: choice,
            raw,
            stream,
            visible,
            handoff,
            actions,
            display,
        })
    });
    let d = display.read();
    if inject {
        OBSERVED.with(|s| {
            s.set(
                text(&d) == ["A", "frozen"]
                    && d.entries
                        .iter()
                        .any(|e| matches!(e, TranscriptEntry::Activity(_))),
            )
        });
    }
    rsx! {}
}
fn open(i: &mut Inputs, id: &str) {
    i.selected.set(id.into());
    let mut view = View {
        id: id.into(),
        loaded: true,
        epoch: Some(HistoryEpoch {
            session: 1,
            revision: 0,
        }),
        ..Default::default()
    };
    if !id.is_empty() {
        view.snapshot.entries.push(
            serde_json::from_value(
                serde_json::json!({"seq":1, "role":"assistant", "content":id, "created_at":2.0}),
            )
            .unwrap(),
        );
    }
    i.view.set(view);
    i.visible.set(i.raw.peek().streams.get(id).cloned());
}
fn fixture() -> VirtualDom {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dom
}
fn step(dom: &mut VirtualDom, change: impl FnOnce(&mut Inputs)) -> ConversationDisplay {
    let mut i = INPUT.with(|s| s.borrow().unwrap());
    let first = dom.in_scope(ScopeId::ROOT, || {
        change(&mut i);
        (i.display)()
    });
    dom.render_immediate(&mut NoOpMutations);
    let settled = dom.in_scope(ScopeId::ROOT, || (i.display)());
    assert!(
        first == settled,
        "first display differed from settled for {}: {:?} → {:?}",
        first.id,
        text(&first),
        text(&settled)
    );
    first
}
fn text(d: &ConversationDisplay) -> Vec<&str> {
    d.entries
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Assistant { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
#[test]
fn new_chat_clears_the_previous_stream_before_the_first_read() {
    let mut dom = fixture();
    dom.in_scope(ScopeId::ROOT, || {
        let mut i = INPUT.with(|s| s.borrow().unwrap());
        i.stream.write().assistant_sequence.insert("A".into(), 101);
        i.raw.write().reasoning.insert("A".into(), "thought".into());
        i.raw.write().streams.insert("A".into(), "tail".into());
        open(&mut i, "A");
    });
    dom.render_immediate(&mut NoOpMutations);
    let d = step(&mut dom, |i| open(i, ""));
    assert!(d.entries.is_empty());
    let d = step(&mut dom, |i| open(i, "B"));
    assert_eq!(text(&d), ["B"]);
    assert_eq!(d.entries.len(), 1);
    let d = step(&mut dom, |i| open(i, "A"));
    assert_eq!(text(&d), ["A", "tail"]);
    assert_eq!(d.entries.len(), 3);
}
#[test]
fn equal_streams_still_switch_canonical_rows_immediately() {
    let mut dom = fixture();
    dom.in_scope(ScopeId::ROOT, || {
        let mut i = INPUT.with(|s| s.borrow().unwrap());
        open(&mut i, "A");
    });
    dom.render_immediate(&mut NoOpMutations);
    let d = step(&mut dom, |i| open(i, "B"));
    assert_eq!(text(&d), ["B"]);
}

#[test]
fn selected_mismatch_and_loading_never_show_previous_rows() {
    let mut dom = fixture();
    step(&mut dom, |i| open(i, "A"));
    let d = step(&mut dom, |i| {
        i.selected.set("target".into());
        i.view.write().unseen += 1;
    });
    assert!(matches!(d.history, HistoryState::Loading) && d.entries.is_empty());
    let d = step(&mut dom, |i| {
        open(i, "target");
        let mut v = i.view.write();
        v.loaded = false;
        v.snapshot.entries.clear();
    });
    assert!(matches!(d.history, HistoryState::Loading) && d.entries.is_empty());
    let d = step(&mut dom, |i| open(i, "target"));
    assert!(matches!(d.history, HistoryState::Ready { .. }));
    assert_eq!(text(&d), ["target"]);
    assert!(!d
        .entries
        .iter()
        .any(|e| matches!(e, TranscriptEntry::Ask(_))));
    let d = step(&mut dom, |i| {
        let end = HistorySyncResponse::test_page(HistoryMode::Same, 1, vec![], None);
        i.view.write().snapshot.commit(&end, 0);
    });
    assert!(d
        .entries
        .iter()
        .any(|e| matches!(e, TranscriptEntry::Ask(_))));
}

#[test]
fn a_view_from_a_stale_session_shows_no_queued_rows() {
    let mut dom = fixture();
    let d = step(&mut dom, |i| {
        open(i, "A");
        let session = Session {
            user: Some("u".into()),
            revision: 1,
        };
        i.actions.user.write().user = Some(
            serde_json::from_value(serde_json::json!(
                {"id":"u", "display_name":"U", "created_at":0}
            ))
            .unwrap(),
        );
        i.actions.flow.write().session = session.clone();
        let mut view = i.view.write();
        view.session = Some(session);
        view.inbox.push(
            serde_json::from_value(serde_json::json!({
                "id":"own", "sender":{"kind":"user", "id":"u"}, "msg_type":"standard",
                "urgency":"normal", "payload":"queued", "processed":false, "created_at":1
            }))
            .unwrap(),
        );
    });
    assert_eq!(d.queue.len(), 1);
    let d = step(&mut dom, |i| {
        i.actions.flow.write().session.revision += 1;
        i.view.write().unseen += 1;
    });
    assert!(d.queue.is_empty());
}

#[test]
fn held_reasoning_yields_to_canonical_insertion_and_preview_expiry() {
    let mut dom = fixture();
    let d = step(&mut dom, |i| {
        open(i, "chat");
        i.stream.write().connected = true;
        i.visible.set(Some("held".into()));
        let mut h = i.handoff.write();
        h.observe(
            Some(ReadIdentity {
                agent: "chat".into(),
                session: 1,
                revision: 0,
                generation: 0,
            }),
            Some("held"),
            0,
            false,
        );
        h.hold_reasoning(Some("thinking"));
    });
    assert_eq!(text(&d), ["chat", "held"]);
    assert!(matches!(d.entries[1], TranscriptEntry::Activity(_)));
    let d = step(&mut dom, |i| {
        i.stream.write().assistant_sequence.insert("chat".into(), 1);
        i.view.write().unseen += 1;
    });
    assert_eq!(text(&d), ["held"]);
    assert_eq!(d.entries.len(), 1);
    let d = step(&mut dom, |i| {
        i.visible.set(None);
        i.view.write().unseen += 1;
    });
    assert_eq!(text(&d), ["chat"]);
}

#[test]
fn render_refreshes_reasoning_even_with_a_clean_display_and_frozen_typing() {
    let mut dom = fixture();
    step(&mut dom, |i| {
        open(i, "A");
        i.visible.set(Some("frozen".into()));
    });
    let before = (PROJECT.with(Cell::get), TRANSCRIPTS.with(Cell::get));
    INJECT.with(|s| s.set(true));
    dom.mark_dirty(ScopeId::APP);
    dom.render_immediate(&mut NoOpMutations);
    assert!(!INJECT.with(Cell::get));
    assert!(OBSERVED.with(Cell::get));
    for n in 1..5 {
        dom.in_scope(ScopeId::ROOT, || {
            let mut i = INPUT.with(|s| s.borrow().unwrap());
            i.visible.set(Some("x".repeat(n)));
            i.raw.write().streams.insert("A".into(), "x".repeat(n + 1));
        });
        dom.render_immediate(&mut NoOpMutations);
    }
    assert_eq!(
        before,
        (PROJECT.with(Cell::get), TRANSCRIPTS.with(Cell::get))
    );
}
