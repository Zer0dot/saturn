use super::*;
use crate::models::{AgentNode, AgentStatus};

#[test]
fn live_capabilities_and_operation_identity_are_rechecked_without_mutating_graph_or_selection() {
    fn root() -> Element {
        let session = SectionSession {
            user_id: "human".into(),
            epoch: 3,
        };
        let input = use_signal({
            let session = session.clone();
            move || SectionsInput {
                session: Some(session),
                active: None,
                is_current: Callback::new(|_| true),
            }
        });
        let state = use_signal({
            let session = session.clone();
            move || State {
                session: Some(session),
                ..Default::default()
            }
        });
        let mut graph = use_signal(GraphState::default);
        let mut ui = use_signal(UiState::default);
        ui.write().selected_node = Some("b".into());
        let mut node = AgentNode::new("a".into(), "Agent A".into(), None, None, None);
        graph.write().nodes.insert("a".into(), node.clone());
        let mounted = crate::helpers::hooks::use_mounted();
        let mut controller = Controller {
            input,
            state,
            graph,
            ui,
            avatar: use_signal(AvatarModalState::default),
            on_committed: EventHandler::new(|_| {}),
            mounted: use_signal(|| mounted),
            avatar_owner: use_signal(|| std::rc::Rc::new(std::cell::RefCell::new(None))),
        };
        controller.request(ManagementIntent::Terminate(vec![
            "a".into(),
            "a".into(),
            "local-draft".into(),
        ]));
        assert_eq!(
            controller
                .state
                .peek()
                .confirmation
                .as_ref()
                .unwrap()
                .targets,
            vec!["a"]
        );
        assert_eq!(
            controller
                .state
                .peek()
                .confirmation
                .as_ref()
                .unwrap()
                .selected
                .as_deref(),
            Some("b")
        );
        assert_eq!(ui.peek().selected_node.as_deref(), Some("b"));
        assert_eq!(graph.peek().nodes["a"].status, AgentStatus::Idle);
        controller.state.write().pending = Some(9);
        assert!(controller.current(&session, 9));
        controller.state.write().pending = Some(10);
        assert!(!controller.current(&session, 9));
        node.status = AgentStatus::Terminated;
        graph.write().nodes.insert("a".into(), node);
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
        controller.state.write().session = None;
        assert!(!controller.current(&session, 10));
        assert_eq!(ui.peek().selected_node.as_deref(), Some("b"));
        rsx! {}
    }
    VirtualDom::new(root).rebuild_in_place();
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
