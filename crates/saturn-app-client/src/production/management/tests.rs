use super::*;
use crate::models::{AgentNode, AgentStatus, ToastKind};
use dioxus::dioxus_core::NoOpMutations;
use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

// Only HTTP I/O is replaced: the tests execute the real Controller, admission
// checks, task ownership and completion code inside a real Dioxus VirtualDom.
pub(super) mod request_api {
    pub use crate::net::api::{
        restore_agent, restore_error_message, retry_agent, ClearAllResponse, StopAllResponse,
        TerminatedAgent,
    };

    pub async fn clear_all() -> Result<ClearAllResponse, String> {
        let request = super::held();
        request.calls.borrow_mut().push("clear-all".into());
        super::HeldResponse(request).await;
        Ok(ClearAllResponse {
            agents_cleared: 2,
            messages_deleted_total: 3,
            outbound_callbacks_failed: 4,
            awaiting_user_callbacks_failed: 5,
            inbound_callbacks_failed: 6,
            auto_terminated_forks: 7,
        })
    }

    pub async fn stop_all() -> Result<StopAllResponse, String> {
        let request = super::held();
        request.calls.borrow_mut().push("stop-all".into());
        super::HeldResponse(request).await;
        Ok(StopAllResponse {
            stopped: 2,
            obligations_failed_total: 1,
        })
    }

    pub async fn terminate_agent(id: &str) -> Result<(), String> {
        let request = super::held();
        request.calls.borrow_mut().push(id.to_string());
        super::HeldResponse(request.clone()).await;
        let failure = request.failure.borrow().clone();
        failure.map_or(Ok(()), Err)
    }

    pub async fn fetch_terminated_agents() -> Result<Vec<TerminatedAgent>, String> {
        let request = super::held();
        if request.hold_reads.get() {
            request.calls.borrow_mut().push("terminated-read".into());
            super::HeldResponse(request).await;
        }
        Ok(vec![TerminatedAgent {
            id: "restorable".into(),
            title: "Restorable".into(),
            role: None,
            ephemeral_parent_id: None,
        }])
    }
}

#[derive(Default)]
struct HeldRequest {
    released: Cell<bool>,
    polled: Cell<bool>,
    dropped: Cell<bool>,
    hold_reads: Cell<bool>,
    intent: RefCell<Option<ManagementIntent>>,
    failure: RefCell<Option<String>>,
    calls: RefCell<Vec<String>>,
    waker: RefCell<Option<Waker>>,
}
struct HeldResponse(Rc<HeldRequest>);
impl Future for HeldResponse {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.0.polled.set(true);
        if self.0.released.get() {
            Poll::Ready(())
        } else {
            *self.0.waker.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}
impl Drop for HeldResponse {
    fn drop(&mut self) {
        self.0.dropped.set(true);
    }
}

#[derive(Clone, Copy)]
struct LifetimeHost {
    controller: Controller,
    show_body: Signal<bool>,
    commits: Signal<Vec<ManagementCommitted>>,
    notices: Signal<Vec<(ToastKind, String)>>,
}
thread_local! {
    static HELD: RefCell<Rc<HeldRequest>> = RefCell::new(Rc::new(HeldRequest::default()));
    static HOST: Cell<Option<LifetimeHost>> = const { Cell::new(None) };
    static START: Cell<Option<EventHandler<()>>> = const { Cell::new(None) };
    static SHOW_OWNER: Cell<Option<Signal<bool>>> = const { Cell::new(None) };
}
fn held() -> Rc<HeldRequest> {
    HELD.with(|request| request.borrow().clone())
}
fn lifetime_host() -> LifetimeHost {
    HOST.with(Cell::get).unwrap()
}
fn lifetime_root() -> Element {
    let show_owner = use_signal(|| true);
    SHOW_OWNER.with(|show| show.set(Some(show_owner)));
    rsx! { if *show_owner.read() { LifetimeOwner {} } }
}
fn session() -> SectionSession {
    SectionSession {
        user_id: "human".into(),
        epoch: 3,
    }
}
/// A live Controller over test-owned signals: graph `a`, UI selection `b`.
fn use_test_controller(
    selected: &[&str],
    on_committed: EventHandler<ManagementCommitted>,
    on_notice: EventHandler<(ToastKind, String)>,
) -> Controller {
    let input = use_signal(|| SectionsInput {
        session: Some(session()),
        active: None,
        is_current: Callback::new(|_| true),
    });
    let selected = selected.iter().map(|id| id.to_string()).collect();
    let state = use_signal(|| State {
        session: Some(session()),
        selected,
        ..Default::default()
    });
    let graph = use_signal(|| {
        let mut graph = GraphState::default();
        graph.nodes.insert(
            "a".into(),
            AgentNode::new("a".into(), "Agent A".into(), None, None, None),
        );
        graph
    });
    let ui = use_signal(|| UiState {
        selected_node: Some("b".into()),
        ..Default::default()
    });
    let mounted = crate::helpers::hooks::use_mounted();
    Controller {
        owner: dioxus::dioxus_core::current_scope_id(),
        input,
        state,
        graph,
        ui,
        avatar: use_signal(AvatarModalState::default),
        on_committed,
        on_notice,
        mounted: use_signal(|| mounted),
        avatar_owner: use_signal(|| Rc::new(RefCell::new(None))),
    }
}
#[component]
fn LifetimeOwner() -> Element {
    let mut commits = use_signal(Vec::new);
    let mut notices = use_signal(Vec::new);
    let controller = use_test_controller(
        &["a", "b"],
        EventHandler::new(move |event| commits.write().push(event)),
        use_callback(move |notice| notices.write().push(notice)),
    );
    let show_body = use_signal(|| true);
    HOST.with(|host| {
        host.set(Some(LifetimeHost {
            controller,
            show_body,
            commits,
            notices,
        }))
    });
    rsx! { if *show_body.read() { LifetimeBody { controller } } }
}
#[component]
fn LifetimeBody(controller: Controller) -> Element {
    // As in ManagementBody, the callback originates in the category child.
    let start = EventHandler::new(move |_| {
        controller.request(if held().hold_reads.get() {
            ManagementIntent::Open
        } else {
            let intent = held().intent.borrow().clone();
            intent.unwrap_or_else(|| ManagementIntent::Terminate(vec!["a".into()]))
        })
    });
    START.with(|action| action.set(Some(start)));
    rsx! { div {} }
}
fn start_held_operation(hold_reads: bool) -> VirtualDom {
    let request = Rc::new(HeldRequest::default());
    request.hold_reads.set(hold_reads);
    start_held_request(request)
}
fn start_held_request(request: Rc<HeldRequest>) -> VirtualDom {
    HELD.with(|held| *held.borrow_mut() = request);
    let mut dom = VirtualDom::new(lifetime_root);
    dom.rebuild_in_place();
    let action = START.with(Cell::get).unwrap();
    dom.in_runtime(|| action.call(()));
    dom.render_immediate(&mut NoOpMutations);
    assert!(
        held().polled.get(),
        "the actual request future must reach its hold"
    );
    assert!(!held().dropped.get());
    dom.in_runtime(|| lifetime_host().show_body.set(false));
    dom.render_immediate(&mut NoOpMutations);
    dom
}
fn release_response(dom: &mut VirtualDom) {
    let request = held();
    request.released.set(true);
    if let Some(waker) = request.waker.borrow_mut().take() {
        waker.wake();
    }
    dom.render_immediate(&mut NoOpMutations);
}

#[test]
fn held_mutation_survives_category_unmount_and_finishes_without_changing_live_selection() {
    let mut dom = start_held_operation(false);
    let host = lifetime_host();
    assert!(
        !held().dropped.get(),
        "Files must not cancel the parent's operation"
    );
    assert!(host.controller.state.peek().pending.is_some());
    release_response(&mut dom);
    let state = host.controller.state.peek();
    assert!(state.pending.is_none());
    assert_eq!(
        &*host.notices.peek(),
        &[(
            ToastKind::Success,
            "a: Terminated; history retained, workspace removed".into()
        )]
    );
    assert_eq!(
        state
            .selected
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["b"]
    );
    assert_eq!(
        host.controller.ui.peek().selected_node.as_deref(),
        Some("b")
    );
    assert_eq!(
        host.controller.graph.peek().nodes["a"].status,
        AgentStatus::Idle
    );
    assert_eq!(&*held().calls.borrow(), &["a"]);
    assert_eq!(host.commits.peek().len(), 1);
    assert_eq!(
        host.commits.peek()[0].selected_at_request.as_deref(),
        Some("b")
    );
    assert_eq!(host.commits.peek()[0].affected_ids, vec!["a"]);
}

#[test]
fn failed_termination_is_an_error_notice_not_a_permanent_management_result() {
    let mut dom = start_held_operation(false);
    *held().failure.borrow_mut() = Some("unavailable".into());
    release_response(&mut dom);
    let host = lifetime_host();
    assert!(host.controller.state.peek().pending.is_none());
    assert!(host.commits.peek().is_empty());
    assert_eq!(
        &*host.notices.peek(),
        &[(ToastKind::Error, "a: Terminate failed: unavailable".into())]
    );
}

#[test]
fn canvas_wide_results_are_expiring_notices_not_a_permanent_management_panel() {
    let cases = [
        (
            ManagementIntent::StopAll,
            "stop-all",
            "Canvas stop: Stopped 2 agents; 1 pending callbacks failed",
        ),
        (
            ManagementIntent::ClearPending,
            "clear-all",
            "Canvas inbox clear: Cleared 3 queued messages from 2 agents; 4 outbound, \
             5 user and 6 inbound callbacks failed; 7 forks auto-terminated",
        ),
    ];
    for (intent, call, notice) in cases {
        let request = Rc::new(HeldRequest::default());
        *request.intent.borrow_mut() = Some(intent);
        let mut dom = start_held_request(request);
        assert_eq!(&*held().calls.borrow(), &[call]);
        release_response(&mut dom);
        let host = lifetime_host();
        assert!(host.controller.state.peek().pending.is_none());
        assert_eq!(
            &*host.notices.peek(),
            &[(ToastKind::Success, notice.into())]
        );
    }
}

#[test]
fn per_agent_outcomes_report_membership_change_and_notice() {
    let err = |error: &str| Err(error.to_owned());
    let cases = [
        (
            Action::Terminate,
            Ok(()),
            true,
            Ok("Terminated; history retained, workspace removed"),
        ),
        (
            Action::Terminate,
            err("409 already_terminated"),
            true,
            Ok("Already terminated"),
        ),
        (
            Action::Terminate,
            err("boom"),
            false,
            Err("Terminate failed: boom"),
        ),
        (
            Action::Restore,
            Ok(()),
            true,
            Ok("Restored with an empty workspace"),
        ),
        (
            Action::Restore,
            err("409 not_terminated"),
            false,
            Ok("Already live; not restored again"),
        ),
        (
            Action::Restore,
            err("boom"),
            false,
            Err("Restore failed: boom"),
        ),
        (Action::RetryFailed, Ok(()), false, Ok("Retry requested")),
        (
            Action::RetryFailed,
            err("boom"),
            false,
            Err("Retry failed: boom"),
        ),
    ];
    for (action, response, affected, notice) in cases {
        let notice = notice.map(str::to_owned).map_err(str::to_owned);
        assert_eq!(
            mutate::outcome(action, response.clone()),
            (affected, notice),
            "{action:?} {response:?}"
        );
    }
}

#[test]
fn a_second_request_while_one_is_held_sends_nothing() {
    let mut dom = start_held_operation(false);
    let mut controller = lifetime_host().controller;
    let ticket = controller.state.peek().pending;
    dom.in_runtime(|| {
        controller.graph.write().nodes.insert(
            "b".into(),
            AgentNode::new("b".into(), "Agent B".into(), None, None, None),
        );
        controller.request(ManagementIntent::Terminate(vec!["b".into()]));
        controller.request(ManagementIntent::StopAll);
    });
    dom.render_immediate(&mut NoOpMutations);
    assert_eq!(&*held().calls.borrow(), &["a"]);
    assert_eq!(controller.state.peek().pending, ticket);
    release_response(&mut dom);
    assert_eq!(&*held().calls.borrow(), &["a"]);
}

#[test]
fn repeated_termination_emits_distinct_notices_without_replacing_the_previous_one() {
    let mut dom = start_held_operation(false);
    release_response(&mut dom);
    let mut host = lifetime_host();
    let first = host.notices.peek()[0].clone();
    dom.in_runtime(|| {
        host.controller.graph.write().nodes.insert(
            "b".into(),
            AgentNode::new("b".into(), "Agent B".into(), None, None, None),
        );
        host.controller
            .request(ManagementIntent::Terminate(vec!["b".into()]));
    });
    dom.render_immediate(&mut NoOpMutations);
    assert_eq!(&*held().calls.borrow(), &["a", "b"]);
    assert!(host.controller.state.peek().pending.is_none());
    assert_eq!(host.notices.peek().len(), 2);
    assert_eq!(host.notices.peek()[0], first);
    assert_eq!(host.notices.peek()[1].0, ToastKind::Success);
    assert_eq!(
        host.notices.peek()[1].1,
        "b: Terminated; history retained, workspace removed"
    );
}

#[test]
fn held_read_survives_category_unmount_and_clears_loading() {
    let mut dom = start_held_operation(true);
    assert!(
        !held().dropped.get(),
        "Files must not cancel the parent's read"
    );
    assert!(lifetime_host().controller.state.peek().loading);
    release_response(&mut dom);
    let controller = lifetime_host().controller;
    assert!(!controller.state.peek().loading);
    assert_eq!(controller.state.peek().terminated[0].id, "restorable");
    assert_eq!(&*held().calls.borrow(), &["terminated-read"]);
}

#[test]
fn stale_operation_ticket_cannot_complete_the_newer_operation() {
    let mut dom = start_held_operation(false);
    let mut controller = lifetime_host().controller;
    let newer_ticket = controller.state.peek().pending.unwrap() + 1;
    dom.in_runtime(|| controller.state.write().pending = Some(newer_ticket));
    release_response(&mut dom);
    assert_eq!(controller.state.peek().pending, Some(newer_ticket));
    assert!(controller.state.peek().selected.contains("a"));
    assert!(lifetime_host().commits.peek().is_empty());
    assert!(lifetime_host().notices.peek().is_empty());
}

#[test]
fn replaced_user_or_session_cannot_complete_an_old_operation() {
    for replacement in [
        SectionSession {
            user_id: "other-human".into(),
            epoch: 3,
        },
        SectionSession {
            user_id: "human".into(),
            epoch: 4,
        },
    ] {
        let mut dom = start_held_operation(false);
        let mut controller = lifetime_host().controller;
        dom.in_runtime(|| controller.input.write().session = Some(replacement));
        release_response(&mut dom);
        assert!(controller.state.peek().pending.is_some());
        assert!(controller.state.peek().selected.contains("a"));
        assert!(lifetime_host().commits.peek().is_empty());
        assert!(lifetime_host().notices.peek().is_empty());
    }
}

#[test]
fn dropping_the_configuration_owner_still_cancels_a_held_operation() {
    let mut dom = start_held_operation(false);
    let request = held();
    assert!(!request.dropped.get());
    dom.in_runtime(|| SHOW_OWNER.with(|show| show.get().unwrap().set(false)));
    dom.render_immediate(&mut NoOpMutations);
    assert!(
        request.dropped.get(),
        "work is not moved to root or spawn_forever"
    );
}

#[test]
fn live_capabilities_and_operation_identity_are_rechecked_without_mutating_graph_or_selection() {
    fn root() -> Element {
        let mut controller =
            use_test_controller(&[], EventHandler::new(|_| {}), use_callback(|_| {}));
        let (mut graph, ui) = (controller.graph, controller.ui);
        let plan = controller
            .plan(ManagementIntent::Terminate(vec![
                "a".into(),
                "a".into(),
                "local-draft".into(),
            ]))
            .unwrap();
        assert_eq!(plan.targets, vec!["a"]);
        assert_eq!(plan.selected.as_deref(), Some("b"));
        assert_eq!(ui.peek().selected_node.as_deref(), Some("b"));
        assert_eq!(graph.peek().nodes["a"].status, AgentStatus::Idle);
        controller.state.write().pending = Some(9);
        assert!(controller.current(&session(), 9));
        controller.state.write().pending = Some(10);
        assert!(!controller.current(&session(), 9));
        graph.write().nodes.get_mut("a").unwrap().status = AgentStatus::Terminated;
        assert!(!controller.capable(Action::Terminate, "a"));
        controller
            .state
            .write()
            .terminated
            .push(api::TerminatedAgent {
                id: "a".into(),
                title: "Agent A".into(),
                role: None,
                ephemeral_parent_id: None,
            });
        assert!(controller.capable(Action::Restore, "a"));
        graph
            .write()
            .nodes
            .get_mut("a")
            .unwrap()
            .ephemeral_parent_id = Some("parent".into());
        assert!(!controller.capable(Action::Restore, "a"));
        controller.state.write().pending = None;
        let mut failed = AgentNode::new("failed".into(), "Failed".into(), None, None, None);
        failed.status = AgentStatus::Errored;
        graph
            .write()
            .nodes
            .insert(failed.id.clone(), failed.clone());
        let mut ephemeral = failed.clone();
        ephemeral.id = "fork".into();
        ephemeral.ephemeral_parent_id = Some("failed".into());
        graph.write().nodes.insert(ephemeral.id.clone(), ephemeral);
        let mut local = failed.clone();
        local.id = "local-pending".into();
        graph.write().nodes.insert(local.id.clone(), local);
        let plan = controller.plan(ManagementIntent::RetryFailed).unwrap();
        assert_eq!(plan.targets, vec!["failed"]);
        graph.write().nodes.get_mut("failed").unwrap().status = AgentStatus::Executing;
        assert!(!controller.capable(Action::RetryFailed, "failed"));
        assert_eq!(ui.peek().selected_node.as_deref(), Some("b"));
        controller.state.write().session = None;
        assert!(!controller.current(&session(), 10));
        assert_eq!(ui.peek().selected_node.as_deref(), Some("b"));
        rsx! {}
    }
    crate::helpers::testing::check_component(root);
}

#[test]
fn operation_target_guards_writes_and_avatar_not_local_selection_or_reads() {
    let mut state = State::default();
    state.selected.insert("a".into());
    state.loading = true;
    state.error = Some("Read failed".into());
    assert!(!operation_target(&state).blocks_close());
    state.pending = Some(1);
    assert!(operation_target(&state).blocks_close());
    assert!(!operation_target(&state).can_discard());
    state.pending = None;
    state.avatar_pending = true;
    assert!(!operation_target(&state).can_discard());
    state.avatar_pending = false;
    assert!(!operation_target(&state).blocks_close());
}
