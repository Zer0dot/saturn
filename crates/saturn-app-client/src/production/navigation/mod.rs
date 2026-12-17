//! Production graph/header/navigation adapter. Existing App contexts and transport only.
#[cfg(any(target_arch = "wasm32", test))]
mod browser_history;
mod canvases;
mod favorites;
mod import_canvas;
pub(super) mod projection;
pub(super) mod routes;
mod state;

use super::contract::NavigationAdapter;
use crate::models::{
    ConnectionState, CurrentUserState, GraphState, ToastKind, ToastState, UiState, UsersState,
};
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::surfaces::shell::{
    AgentAction, AgentMenuModel, HeaderModel, NavigationModel, NeedsYouRow, ShellIntent,
    SidebarState,
};
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};
use state::{guarded_dispatch, Action, DispatchContext, Requests, Ticket};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, PartialEq)]
struct Presentation {
    sidebar: SidebarState,
    left_widgets_seen: bool,
    needs_open: bool,
    favorites_open: bool,
    recent_open: bool,
    agents_open: bool,
    launcher_open: bool,
    query: String,
    recent: Vec<String>,
    menu_open: bool,
    agent_menu: Option<(String, f64, f64)>,
}
impl Presentation {
    fn new(chat_width: u32) -> Self {
        Self {
            sidebar: SidebarState {
                collapsed: read_sidebar_collapsed(chat_width),
                ..SidebarState::default()
            },
            left_widgets_seen: false,
            needs_open: true,
            favorites_open: true,
            recent_open: true,
            agents_open: true,
            launcher_open: false,
            query: String::new(),
            recent: Vec::new(),
            menu_open: false,
            agent_menu: None,
        }
    }

    fn reveal_left_widgets(&mut self, viewport: f64) {
        if self.left_widgets_seen {
            return;
        }
        self.left_widgets_seen = true;
        // Even when only the drawer tab fits, expanded navigation covers it.
        if viewport >= 900. && !self.sidebar.dragging {
            self.sidebar.collapsed = true;
        }
    }
}
#[derive(Clone, PartialEq)]
struct Confirmation {
    agent_id: String,
    user_id: String,
    title: String,
    action: Action,
    selection_revision: u64,
}

pub(super) fn use_navigation(
    needs_you: Vec<NeedsYouRow>,
    left_map: bool,
) -> (NavigationAdapter, Callback<(), (u64, bool, String)>) {
    let graph = use_context::<Signal<GraphState>>();
    let ui = use_context::<Signal<UiState>>();
    let connection = use_context::<Signal<ConnectionState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();
    let users = use_context::<Signal<UsersState>>();
    let chat_width = crate::settings::chat_width(ui.read().chat_width);
    let selected = ui.read().selected_node.clone();
    let has_left_widgets = saturn_app_client::scenes::use_has_left_widgets() || left_map;
    let mut presentation = use_signal(move || Presentation::new(chat_width));
    let mut launcher_epoch = use_signal(|| 0u64);
    let launcher_snapshot = use_callback(move |()| {
        let p = presentation.peek();
        (*launcher_epoch.peek(), p.launcher_open, p.query.clone())
    });
    let mut requests = use_signal(Requests::default);
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut confirmation = use_signal(|| None::<Confirmation>);
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    let drop_alive = alive.clone();
    use_drop(move || drop_alive.set(false));

    // Observe existing session/selection, never create a second selected-agent store.
    // Peek the local bookkeeper to avoid subscribing the effect to its own writes.
    use_effect(use_reactive!(|selected, has_left_widgets, chat_width| {
        let user = authenticated_user(&current_user.read());
        let old = requests.peek().clone();
        let mut next = old.clone();
        favorites::observe(&mut next, user.as_deref(), selected.as_deref());
        if old != next {
            if old.session != next.session {
                launcher_epoch += 1;
                presentation.set(Presentation::new(chat_width));
            } else if old.selection_revision != next.selection_revision {
                launcher_epoch += 1;
                let mut p = presentation.write();
                p.left_widgets_seen = false;
                p.menu_open = false;
                p.agent_menu = None;
                p.launcher_open = false;
                p.query.clear();
                if let Some(id) = selected.as_ref() {
                    state::record_recent(&mut p.recent, id);
                }
            }
            confirmation.set(None);
            requests.set(next);
        }
        // Only the first left tile per selection can override an open sidebar.
        if selected.is_some() && has_left_widgets {
            presentation.write().reveal_left_widgets(viewport_width());
        }
    }));

    let execute = use_callback(move |confirm: Confirmation| {
        let user = authenticated_user(&current_user.peek());
        let selected = ui.peek().selected_node.clone();
        favorites::observe(&mut requests.write(), user.as_deref(), selected.as_deref());
        // A dialog action belongs to the exact session and selection that opened it.
        if user.as_deref() != Some(confirm.user_id.as_str())
            || selected.as_deref() != Some(confirm.agent_id.as_str())
            || requests.peek().selection_revision != confirm.selection_revision
        {
            confirmation.set(None);
            return;
        }
        let supported = graph
            .peek()
            .nodes
            .get(&confirm.agent_id)
            .map(|n| action_supported(n, confirm.action))
            .unwrap_or(false);
        if !supported || !connection.peek().sse_connected {
            requests.write().error = Some((
                confirm.agent_id.clone(),
                "Agent action unavailable. Reconnect or select a live agent.".into(),
            ));
            confirmation.set(None);
            return;
        }
        let Some(ticket) =
            requests
                .write()
                .begin(&confirm.user_id, &confirm.agent_id, confirm.action)
        else {
            return;
        };
        // Only true while this job is in flight: every exit below retires it.
        let progress = toasts.write().push_with_id(
            ToastKind::Info,
            match confirm.action {
                Action::Stop => "Stopping current turn…",
                Action::Retry => "Retrying agent…",
                Action::Duplicate => "Duplicating agent…",
            },
        );
        confirmation.set(None);
        presentation.write().menu_open = false;
        let task_alive = alive.clone();
        spawn(async move {
            // Admission outside the task is not enough: auth can change before
            // the task's FIRST poll. Revalidate immediately before the first API.
            let result = guarded_dispatch(
                || {
                    if !task_alive.get() {
                        return false;
                    }
                    let (Ok(auth), Ok(selection), Ok(local), Ok(live_graph), Ok(conn)) = (
                        current_user.try_peek(),
                        ui.try_peek(),
                        requests.try_peek(),
                        graph.try_peek(),
                        connection.try_peek(),
                    ) else {
                        return false;
                    };
                    let user = authenticated_user(&auth);
                    local.can_dispatch(
                        &ticket,
                        DispatchContext {
                            user: user.as_deref(),
                            selected: selection.selected_node.as_deref(),
                            alive: task_alive.get(),
                            connected: conn.sse_connected,
                            supported: live_graph
                                .nodes
                                .get(&ticket.agent_id)
                                .is_some_and(|node| action_supported(node, ticket.action)),
                        },
                    )
                },
                || perform(&ticket),
            )
            .await;
            let success = (|| {
                if !task_alive.get() {
                    return None;
                }
                let (Ok(auth), Ok(selection)) = (current_user.try_peek(), ui.try_peek()) else {
                    return None;
                };
                let now_user = authenticated_user(&auth);
                let now_selected = selection.selected_node.clone();
                drop((auth, selection));
                let Ok(mut local) = requests.try_write() else {
                    return None;
                };
                // A stale task must not even resynchronize a new session's state.
                // finish only releases this exact still-current ticket, never a
                // replacement job; feedback additionally requires unchanged selection.
                if !local.finish(&ticket, now_user.as_deref()) {
                    return None;
                }
                // None: this still-current job was withdrawn before dispatch;
                // release its lock without sending or claiming server-side
                // cancellation.
                let result = result?;
                if !local.may_navigate(&ticket, now_user.as_deref(), now_selected.as_deref()) {
                    return None;
                }
                match result {
                    Ok(message) => Some(message),
                    Err(message) => {
                        // Never attach A's failure to B's header after navigation.
                        local.error = Some((ticket.agent_id.clone(), message));
                        None
                    }
                }
            })();
            if let Ok(mut toasts) = toasts.try_write() {
                settle_progress(&mut toasts, progress, success);
            }
        });
    });

    let on_shell_intent = use_callback(move |intent: ShellIntent| {
        match intent {
            ShellIntent::ToggleSidebar => {
                let mut p = presentation.write();
                p.sidebar.collapsed = !p.sidebar.collapsed;
                p.sidebar.dragging = false;
                store_sidebar_collapsed(p.sidebar.collapsed);
            }
            ShellIntent::SidebarChanged(sidebar) => {
                if presentation.peek().sidebar.collapsed != sidebar.collapsed {
                    store_sidebar_collapsed(sidebar.collapsed);
                }
                presentation.write().sidebar = SidebarState {
                    expanded_width: if sidebar.expanded_width.is_finite() {
                        sidebar.expanded_width.clamp(260., 480.)
                    } else {
                        280.
                    },
                    ..sidebar
                }
            }
            ShellIntent::ToggleNeeds => {
                let open = presentation.peek().needs_open;
                presentation.write().needs_open = !open;
            }
            ShellIntent::ToggleFavorites => {
                let open = presentation.peek().favorites_open;
                presentation.write().favorites_open = !open;
            }
            ShellIntent::ToggleRecent => {
                let open = presentation.peek().recent_open;
                presentation.write().recent_open = !open;
            }
            ShellIntent::ToggleSwarm => {
                let open = presentation.peek().agents_open;
                presentation.write().agents_open = !open;
            }
            ShellIntent::ToggleLauncher => {
                launcher_epoch += 1;
                let open = presentation.peek().launcher_open;
                let mut p = presentation.write();
                p.launcher_open = !open;
                p.query.clear();
                p.menu_open = false;
            }
            ShellIntent::LauncherQuery(query) => {
                launcher_epoch += 1;
                presentation.write().query = query;
            }
            ShellIntent::SelectAgent(id) => {
                // Activation closes even when selection is unchanged. The root
                // conversation controller remains the sole selection owner.
                if graph.peek().nodes.get(&id).is_some_and(projection::visible) {
                    let mut p = presentation.write();
                    p.launcher_open = false;
                    p.query.clear();
                    state::record_recent(&mut p.recent, &id);
                }
            }
            ShellIntent::OpenAgentMenu { agent_id, x, y } => {
                if authenticated_user(&current_user.peek()).is_some()
                    && x.is_finite()
                    && y.is_finite()
                    && graph
                        .peek()
                        .nodes
                        .get(&agent_id)
                        .is_some_and(projection::visible)
                {
                    presentation.write().agent_menu = Some((agent_id, x, y));
                }
            }
            ShellIntent::CloseAgentMenu => presentation.write().agent_menu = None,
            ShellIntent::ToggleAgentMenu => {
                let open = presentation.peek().menu_open;
                presentation.write().menu_open = !open;
            }
            ShellIntent::AgentAction { agent_id, action } => {
                let user = authenticated_user(&current_user.peek());
                let selected = ui.peek().selected_node.clone();
                favorites::observe(&mut requests.write(), user.as_deref(), selected.as_deref());
                if selected.as_deref() != Some(agent_id.as_str()) {
                    return;
                }
                let Some(user_id) = user else {
                    return;
                };
                let Some(node) = graph.peek().nodes.get(&agent_id).cloned() else {
                    return;
                };
                if action == AgentAction::ToggleFavorite {
                    if !projection::capabilities(&node).favorite {
                        return;
                    }
                    let mut local = requests.write();
                    if !local.favorites.remove(&agent_id) {
                        local.favorites.insert(agent_id);
                    }
                    favorites::store(&user_id, &local.favorites);
                    presentation.write().menu_open = false;
                    return;
                }
                let action = match action {
                    AgentAction::Stop => Action::Stop,
                    AgentAction::Retry => Action::Retry,
                    AgentAction::Duplicate => Action::Duplicate,
                    _ => return,
                };
                if !action_supported(&node, action)
                    || requests.peek().pending.contains_key(&agent_id)
                {
                    return;
                }
                let confirm = Confirmation {
                    agent_id,
                    user_id,
                    title: node.title,
                    action,
                    selection_revision: requests.peek().selection_revision,
                };
                if !action.requires_confirmation() {
                    execute.call(confirm);
                } else {
                    confirmation.set(Some(confirm));
                }
            }
            // These belong to Conversation/Configuration through the frozen root route.
            _ => {}
        }
    });

    let connected = use_memo(move || connection.read().sse_connected);
    let row_inputs = use_row_inputs(graph, requests, connected);
    let agents = use_memo(move || row_inputs.read().rows());
    let graph_snapshot = graph.read();
    let local = requests.read();
    let connected = connected();
    let agents = agents();
    let p = presentation.read().clone();
    let canvases = canvases::use_canvases(p.sidebar.collapsed);
    let user_name = current_user
        .read()
        .user
        .as_ref()
        .map(|u| {
            if !u.display_name.is_empty() {
                u.display_name.clone()
            } else {
                users
                    .read()
                    .users
                    .get(&u.id)
                    .map(|u| u.display_name.clone())
                    .unwrap_or_default()
            }
        })
        .unwrap_or_default();
    let header = selected.as_deref().and_then(|id| {
        let agent = agents.iter().find(|a| a.id == id)?.clone();
        let node = graph_snapshot.nodes.get(id)?;
        Some(HeaderModel {
            agent,
            capabilities: projection::capabilities(node),
            menu_open: p.menu_open,
            busy: local.pending.contains_key(id) || !connected,
            error: local
                .error
                .as_ref()
                .filter(|(source, _)| source == id)
                .map(|(_, message)| message.clone()),
        })
    });
    let agent_menu = p.agent_menu.as_ref().and_then(|(id, x, y)| {
        let agent = agents.iter().find(|agent| &agent.id == id)?.clone();
        let node = graph_snapshot.nodes.get(id)?;
        Some(AgentMenuModel {
            header: HeaderModel {
                agent,
                capabilities: projection::capabilities(node),
                menu_open: false,
                busy: local.pending.contains_key(id) || !connected,
                error: local
                    .error
                    .as_ref()
                    .filter(|(owner, _)| owner == id)
                    .map(|(_, error)| error.clone()),
            },
            x: *x,
            y: *y,
        })
    });
    let confirmation_value = confirmation();
    let adapter = NavigationAdapter {
        navigation: NavigationModel {
            agent_menu,
            can_manage_agents: false,
            user_name,
            agents,
            needs_you,
            selected_agent: selected,
            needs_open: p.needs_open,
            favorites_open: p.favorites_open,
            recent_open: p.recent_open,
            swarm_open: p.agents_open,
            launcher_open: p.launcher_open,
            launcher_query: p.query,
            launcher_create: false,
            launcher_pending: false,
            launcher_error: None,
            recent_agents: p.recent,
            recent_sent: Vec::new(),
        },
        header,
        sidebar: p.sidebar,
        canvases: canvases.head,
        on_shell_intent,
        overlays: rsx! {
            if let Some(title) = canvases.title {
                document::Title { "{title}" }
            }
            if let Some(confirm)=confirmation_value {
                DialogFrame { id:"production-agent-action", title:if confirm.action==Action::Stop {"Stop current turn?"} else {"Retry agent?"},
                    on_close:move |_| confirmation.set(None),
                    p { class:"px-5 py-3 text-sm",
                        if confirm.action==Action::Stop { "Stop {confirm.title}'s current turn. This does not pause the agent; queued work may run. Pending callbacks can fail." }
                        else { "Retry {confirm.title}'s failed queued message. This does not undo earlier tool effects." }
                    }
                    div { class:"flex justify-end gap-2 px-5 pb-5",
                        ActionButton { label:"Cancel", onclick:move |_| confirmation.set(None) }
                        ActionButton { label:if confirm.action==Action::Stop {"Stop current turn"} else {"Retry"}, tone:ButtonTone::Primary,
                            onclick:move |_| execute.call(confirm.clone()) }
                    }
                }
            }
        },
    };
    (adapter, launcher_snapshot)
}

#[derive(Clone, PartialEq)]
struct RowInputs {
    nodes: std::collections::HashMap<String, projection::NavigationNode>,
    favorites: std::collections::HashSet<String>,
    connected: bool,
}

impl RowInputs {
    fn rows(&self) -> Vec<saturn_app_client::surfaces::shell::AgentRow> {
        projection::rows_from_nodes(&self.nodes, &self.favorites, self.connected)
    }
}

fn use_row_inputs(
    graph: Signal<GraphState>,
    requests: Signal<Requests>,
    connected: Memo<bool>,
) -> Memo<RowInputs> {
    let nodes = use_memo(move || projection::nodes(&graph.read()));
    let favorites = use_memo(move || requests.read().favorites.clone());
    use_memo(move || RowInputs {
        nodes: nodes(),
        favorites: favorites(),
        connected: connected(),
    })
}

fn authenticated_user(auth: &CurrentUserState) -> Option<String> {
    (auth.bootstrap_complete && !auth.loading)
        .then(|| auth.user.as_ref().map(|user| user.id.clone()))
        .flatten()
}

fn action_supported(node: &crate::models::AgentNode, action: Action) -> bool {
    let cap = projection::capabilities(node);
    match action {
        Action::Stop => cap.stop,
        Action::Retry => cap.retry,
        Action::Duplicate => cap.duplicate,
    }
}
/// Settles an agent action's progress notice. The notice only describes an
/// in-flight job, so it is retired on every exit (stale, withdrawn, failed or
/// succeeded); only a current success leaves a result notice. Removal is by id,
/// so a newer job's identical progress notice (fresh id) is never touched.
fn settle_progress(toasts: &mut ToastState, progress: u64, success: Option<String>) {
    toasts.remove(progress);
    if let Some(message) = success {
        toasts.push(ToastKind::Success, message);
    }
}

async fn perform(ticket: &Ticket) -> Result<String, String> {
    match ticket.action {
        Action::Stop => api::stop_agent(&ticket.agent_id)
            .await
            .map(|response| {
                if !response.was_executing {
                    "Agent was already idle.".into()
                } else if response.obligations_failed > 0 {
                    format!(
                        "Current turn stopped; {} pending callbacks failed. Agent is not paused.",
                        response.obligations_failed
                    )
                } else {
                    "Current turn stopped. Agent is not paused.".into()
                }
            })
            .map_err(|_| "Could not stop this agent. Its live state is unchanged here.".into()),
        Action::Retry => api::retry_agent(&ticket.agent_id)
            .await
            .map(|()| "Retry accepted. Waiting for live agent state.".into())
            .map_err(|_| "Could not retry this agent. Try again when connected.".into()),
        // The single existing wrapper owns the duplicate transaction. SSE owns the
        // resulting node; do not create another local draft or steal selection.
        Action::Duplicate => api::duplicate_agent(&ticket.agent_id, None, None)
            .await
            .map(|_| "Agent duplicated. The new agent appears through live updates.".into())
            .map_err(|e| api::duplicate_error_message(&e)),
    }
}

fn sidebar_collapsed(value: Option<&str>, compact: bool) -> bool {
    match value {
        Some("true") => true,
        Some("false") => false,
        _ => compact,
    }
}

fn viewport_width() -> f64 {
    #[cfg(target_arch = "wasm32")]
    if let Some(width) = web_sys::window()
        .and_then(|window| window.inner_width().ok())
        .and_then(|width| width.as_f64())
    {
        return width;
    }
    f64::INFINITY
}

fn initial_sidebar(value: Option<&str>, viewport: f64, chat_width: u32) -> bool {
    let compact = viewport < 900.;
    let left = (viewport - f64::from(chat_width)) / 2.;
    sidebar_collapsed(value, compact) || (!compact && left < SidebarState::default().width())
}

fn read_sidebar_collapsed(chat_width: u32) -> bool {
    #[cfg(target_arch = "wasm32")]
    let value = web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| {
            storage
                .get_item("saturn_ui_sidebar_collapsed")
                .ok()
                .flatten()
        });
    #[cfg(not(target_arch = "wasm32"))]
    let value = None::<String>;
    initial_sidebar(value.as_deref(), viewport_width(), chat_width)
}

fn store_sidebar_collapsed(collapsed: bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(storage) =
        web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    {
        let _ = storage.set_item(
            "saturn_ui_sidebar_collapsed",
            if collapsed { "true" } else { "false" },
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = collapsed;
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    #[test]
    fn one_saved_preference_controls_both_viewports_without_changing_the_fallback() {
        for compact in [false, true] {
            assert!(sidebar_collapsed(Some("true"), compact));
            assert!(!sidebar_collapsed(Some("false"), compact));
            for value in [None, Some(""), Some("TRUE"), Some("1"), Some("null")] {
                assert_eq!(sidebar_collapsed(value, compact), compact);
            }
        }
        assert!(!Presentation::new(700).sidebar.collapsed);
    }

    #[test]
    fn desktop_starts_on_the_rail_only_if_navigation_would_cover_chat() {
        assert!(initial_sidebar(Some("false"), 1024., 700));
        assert!(initial_sidebar(None, 1440., 1000));
        assert!(!initial_sidebar(None, 1440., 700));
        assert!(!initial_sidebar(Some("false"), 390., 700));
    }

    #[test]
    fn first_left_tile_reveals_rail_or_tab_but_respects_reopening() {
        let mut p = Presentation::new(700);
        p.reveal_left_widgets(390.);
        assert!(!p.sidebar.collapsed);
        let mut p = Presentation::new(700);
        p.reveal_left_widgets(1300.);
        assert!(p.sidebar.collapsed);
        p.sidebar.collapsed = false;
        p.reveal_left_widgets(1440.);
        assert!(!p.sidebar.collapsed);
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::RefCell;

    type Inputs = (
        Signal<GraphState>,
        Signal<Requests>,
        Signal<ConnectionState>,
        Signal<String>,
    );
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static PROJECTS: Cell<usize> = const { Cell::new(0) };
    }

    fn root() -> Element {
        let graph = use_signal(|| {
            let node = crate::models::AgentNode::new("a".into(), "A".into(), None, None, None);
            GraphState {
                nodes: [("a".into(), node)].into(),
                ..Default::default()
            }
        });
        let requests = use_signal(Requests::default);
        let connection = use_signal(|| ConnectionState {
            sse_connected: true,
            ..Default::default()
        });
        let draft = use_signal(String::new);
        INPUTS.with(|slot| *slot.borrow_mut() = Some((graph, requests, connection, draft)));
        let connected = use_memo(move || connection.read().sse_connected);
        let inputs = use_row_inputs(graph, requests, connected);
        let rows = use_memo(move || {
            PROJECTS.with(|count| count.set(count.get() + 1));
            inputs.read().rows()
        });
        let _ = rows();
        let _ = draft();
        rsx! {}
    }

    #[test]
    fn draft_timestamp_and_unrendered_fields_skip_navigation_projection() {
        PROJECTS.with(|count| count.set(0));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        dom.in_runtime(|| {
            let (mut graph, mut requests, mut connection, mut draft) =
                INPUTS.with(|slot| slot.borrow().unwrap());
            draft.set("typing".into());
            connection.write().last_event_at = Some(123.0);
            // A requests write that changes no rendered row field.
            requests.write().observed_selection = None;
            graph.write().nodes.get_mut("a").unwrap().inbox_count = 4;
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 1);
        dom.in_runtime(|| {
            let (mut graph, _, _, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            graph.write().nodes.get_mut("a").unwrap().title = "Renamed".into();
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 2);
        dom.in_runtime(|| {
            let (_, _, mut connection, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            connection.write().sse_connected = false;
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 3);
        dom.in_runtime(|| {
            let (_, mut requests, _, _) = INPUTS.with(|slot| slot.borrow().unwrap());
            requests.write().favorites.insert("a".into());
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(PROJECTS.with(Cell::get), 4);
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    fn messages(toasts: &ToastState) -> Vec<(ToastKind, String)> {
        toasts
            .toasts
            .iter()
            .map(|toast| (toast.kind.clone(), toast.message.clone()))
            .collect()
    }

    #[test]
    fn withdrawn_stale_or_failed_action_retires_its_progress_notice() {
        // None covers withdrawn-before-dispatch, stale/unmounted tasks and Err
        // (whose failure is shown in the header, not as a contradicting notice).
        let mut toasts = ToastState::default();
        toasts.push(ToastKind::Info, "unrelated");
        let progress = toasts.push_with_id(ToastKind::Info, "Stopping current turn…");
        settle_progress(&mut toasts, progress, None);
        assert_eq!(messages(&toasts), [(ToastKind::Info, "unrelated".into())]);
    }

    #[test]
    fn success_replaces_progress_instead_of_stacking() {
        let mut toasts = ToastState::default();
        let progress = toasts.push_with_id(ToastKind::Info, "Retrying agent…");
        settle_progress(&mut toasts, progress, Some("Agent retried".into()));
        assert_eq!(
            messages(&toasts),
            [(ToastKind::Success, "Agent retried".into())]
        );
    }

    #[test]
    fn older_job_never_retires_a_newer_jobs_identical_progress() {
        let mut toasts = ToastState::default();
        let older = toasts.push_with_id(ToastKind::Info, "Stopping current turn…");
        let newer = toasts.push_with_id(ToastKind::Info, "Stopping current turn…");
        assert_ne!(older, newer);
        settle_progress(&mut toasts, older, None);
        assert_eq!(
            messages(&toasts),
            [(ToastKind::Info, "Stopping current turn…".into())]
        );
        settle_progress(&mut toasts, newer, None);
        assert!(toasts.toasts.is_empty());
    }
}
