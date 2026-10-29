use super::*;
use crate::models::AgentStatus;
use saturn_app_client::surfaces::shell::DelayedConfirmButton;
use saturn_app_client::ui::ActionButton;

#[component]
pub(super) fn ManagementBody(mut controller: Controller) -> Element {
    let mut avatar_return = use_signal(|| None::<AvatarReturn>);
    use_effect(move || {
        let avatar = controller.avatar.read();
        let state = controller.state.read();
        if let Some((id, session)) =
            avatar
                .agent_id
                .as_ref()
                .zip(state.session.as_ref())
                .filter(|_| {
                    avatar
                        .write_guard
                        .as_ref()
                        .is_some_and(|guard| guard.identity == state.avatar_identity)
                })
        {
            let target = AvatarReturn {
                id: id.clone(),
                session: session.clone(),
                identity: state.avatar_identity,
            };
            if avatar_return.peek().as_ref() != Some(&target) {
                avatar_return.set(Some(target));
            }
        } else if !state.avatar_pending {
            let target = avatar_return.write().take();
            if let Some(target) = target {
                defer_avatar_focus(controller, target);
            }
        }
    });
    let state = controller.state.read();
    let pending = state.pending.is_some() || state.avatar_pending;
    let rows: Vec<_> = {
        let graph = controller.graph.read();
        let mut rows: Vec<_> = graph
            .nodes
            .values()
            .filter(|node| {
                !node.is_ephemeral()
                    && node.status != AgentStatus::Terminated
                    && !node.id.starts_with("local-")
            })
            .map(|node| (node.id.clone(), node.title.clone(), false))
            .collect();
        rows.extend(
            state
                .terminated
                .iter()
                .filter(|row| {
                    graph
                        .nodes
                        .get(&row.id)
                        .is_none_or(|node| node.status == AgentStatus::Terminated)
                })
                .map(|row| (row.id.clone(), row.title.clone(), true)),
        );
        rows.sort_by(|a, b| {
            a.1.to_lowercase()
                .cmp(&b.1.to_lowercase())
                .then(a.0.cmp(&b.0))
        });
        rows
    };
    let confirmation_scope = state
        .session
        .as_ref()
        .map(|s| format!("{}:{}", s.user_id, s.epoch))
        .unwrap_or_default();
    let selected = state.selected.clone();
    let loading = state.loading;
    let error = state.error.clone();
    drop(state);
    let selected_live: Vec<_> = rows
        .iter()
        .filter(|(id, _, terminated)| !terminated && selected.contains(id))
        .map(|(id, _, _)| id.clone())
        .collect();
    let selected_dead: Vec<_> = rows
        .iter()
        .filter(|(id, _, terminated)| *terminated && selected.contains(id))
        .map(|(id, _, _)| id.clone())
        .collect();
    rsx! {
        section {id:"settings-agent-management",class:"settings-section",
                p {class:"ui-secondary","Selection is local. Each bulk request runs independently and reports partial failures. Restoring never recovers old workspace files."}
                div {class:"ui-actions",
                    ActionButton {label:"Refresh agents",disabled:pending || loading,onclick:move |_|controller.load()}
                    ActionButton {label:"Retry failed agents",disabled:pending || !controller.graph.read().nodes.values().any(|node|controller.capable(Action::RetryFailed,&node.id)),onclick:move |_|controller.request_confirmed(ManagementIntent::RetryFailed)}
                    DelayedConfirmButton {identity:format!("{confirmation_scope}:stop-all"),label:"Stop all agents",disabled:pending,on_confirm:move |_|controller.request_confirmed(ManagementIntent::StopAll),description:"Stop current work and fail outbound callbacks. Queued inboxes remain."}
                    DelayedConfirmButton {identity:format!("{confirmation_scope}:clear-pending"),label:"Clear all pending inboxes",disabled:pending,on_confirm:move |_|controller.request_confirmed(ManagementIntent::ClearPending),description:"Drain pending messages and fail related callbacks; history is retained."}
                    DelayedConfirmButton {identity:format!("{confirmation_scope}:terminate:{selected_live:?}"),label:"Terminate selected",disabled:pending || selected_live.is_empty(),on_confirm:move |_|controller.request_confirmed(ManagementIntent::Terminate(selected_live.clone())),description:"Stop work, drain callbacks and remove workspaces. History is retained."}
                    DelayedConfirmButton {identity:format!("{confirmation_scope}:restore:{selected_dead:?}"),label:"Restore selected",disabled:pending || selected_dead.is_empty(),on_confirm:move |_|controller.request_confirmed(ManagementIntent::Restore(selected_dead.clone())),description:"Restore retained identities and history with empty workspaces."}
                }
                if loading {p {role:"status","Loading terminated agents…"}}
                if let Some(error)=error {p {class:"ui-error",role:"alert","{error}"}}
                div {class:"production-agent-list",
                    for (id,title,terminated) in rows {
                        div {class:"production-agent-row",key:"{id}","data-management-agent":id.clone(),
                            label {class:"production-agent-select",
                                input {r#type:"checkbox",checked:selected.contains(&id),disabled:pending,aria_label:format!("Select {title}"),onchange:{let id=id.clone();move |event|{
                                    let session=controller.state.peek().session.clone();
                                    if session.as_ref().is_none_or(|session|!controller.live(session)) || controller.state.peek().pending.is_some(){return;}
                                    if event.checked(){controller.state.write().selected.insert(id.clone());}else{controller.state.write().selected.remove(&id);}
                                }}}
                                span {"{title}"}
                            }
                            span {class:"ui-secondary",if terminated {"Terminated"}else{"Live"}}
                            if terminated {
                                DelayedConfirmButton {identity:format!("{confirmation_scope}:restore:{id}"),label:"Restore",disabled:pending,on_confirm:{let id=id.clone();move |_|controller.request_confirmed(ManagementIntent::Restore(vec![id.clone()]))},description:"Restore history with an empty workspace."}
                            }else{
                                ActionButton {label:"Edit avatar",disabled:pending,onclick:{let id=id.clone();move |_|controller.request(ManagementIntent::EditAvatar(id.clone()))}}
                                DelayedConfirmButton {identity:format!("{confirmation_scope}:terminate:{id}"),label:"Terminate",disabled:pending,on_confirm:{let id=id.clone();move |_|controller.request_confirmed(ManagementIntent::Terminate(vec![id.clone()]))},description:"Stop work, drain callbacks and remove workspace. History is retained."}
                            }
                        }
                    }
                }
                ManagementDialogs { controller, embedded: true }
            }
    }
}

#[component]
pub(super) fn ManagementDialogs(
    mut controller: Controller,
    #[props(default)] embedded: bool,
) -> Element {
    if !embedded
        && controller.input.read().active
            == Some(saturn_app_client::surfaces::settings::Category::Agents)
    {
        return rsx! {};
    }
    let state = controller.state.read();
    let pending = state.pending.is_some() || state.avatar_pending;
    let results = state.results.clone();
    drop(state);
    rsx! {
        if !results.is_empty() {
            // Non-modal feedback: no acknowledgement/result dialog follows a
            // successful operation, and partial failures remain inspectable.
            aside {class:"production-management-feedback", "data-inline": embedded.to_string(),aria_label:"Agent management status",
                if pending {p {role:"status","Operation in progress…"}}
                div {class:"production-management-results",role:"status",
                    for (id,result) in results {
                        match result {Ok(message)=>rsx!{p {"{id}: {message}"}},Err(error)=>rsx!{p {class:"ui-error",role:"alert","{id}: {error}"}}}
                    }
                }
                ActionButton {label:"Dismiss management status",disabled:pending,onclick:move |_|controller.state.write().results.clear()}
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AvatarReturn {
    id: String,
    session: SectionSession,
    identity: u64,
}
impl AvatarReturn {
    #[cfg(any(target_arch = "wasm32", test))]
    fn current(&self, state: &State, avatar_open: bool) -> bool {
        state.session.as_ref() == Some(&self.session)
            && state.avatar_identity == self.identity
            && !state.avatar_pending
            && state.pending.is_none()
            && !avatar_open
    }
}

fn defer_avatar_focus(controller: Controller, target: AvatarReturn) {
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::{closure::Closure, JsCast};
        let Some(window) = web_sys::window() else {
            return;
        };
        let callback = Closure::once(move || {
            if !controller.live(&target.session)
                || !controller.graph.try_peek().is_ok_and(|graph| {
                    graph.nodes.get(&target.id).is_some_and(|node| {
                        !node.is_ephemeral() && node.status != AgentStatus::Terminated
                    })
                })
                || !controller.state.try_peek().is_ok_and(|state| {
                    controller
                        .avatar
                        .try_peek()
                        .is_ok_and(|avatar| target.current(&state, avatar.agent_id.is_some()))
                })
            {
                return;
            }
            let Some(document) = web_sys::window().and_then(|window| window.document()) else {
                return;
            };
            if document
                .active_element()
                .is_some_and(|active| !matches!(active.tag_name().as_str(), "BODY" | "HTML"))
            {
                return;
            }
            let Ok(modals) = document.query_selector_all("dialog:modal") else {
                return;
            };
            if modals.length() != 1
                || !modals.item(0).is_some_and(|modal| {
                    modal.is_same_node(
                        document
                            .get_element_by_id("settings-lane-dialog")
                            .as_ref()
                            .map(|element| element.as_ref()),
                    )
                })
            {
                return;
            }
            let Some(root) = document.get_element_by_id("settings-agent-management") else {
                return;
            };
            let Ok(rows) = root.query_selector_all("[data-management-agent]") else {
                return;
            };
            for index in 0..rows.length() {
                let Some(row) = rows
                    .item(index)
                    .and_then(|row| row.dyn_into::<web_sys::Element>().ok())
                else {
                    continue;
                };
                if row.get_attribute("data-management-agent").as_deref() != Some(&target.id) {
                    continue;
                }
                let Some(button) = row
                    .query_selector("button:not(:disabled)")
                    .ok()
                    .flatten()
                    .filter(|button| button.text_content().as_deref() == Some("Edit avatar"))
                    .and_then(|button| button.dyn_into::<web_sys::HtmlElement>().ok())
                else {
                    return;
                };
                let _ = button.focus();
                break;
            }
        });
        if window
            .request_animation_frame(callback.as_ref().unchecked_ref())
            .is_ok()
        {
            callback.forget();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (controller, target);
    }
}

#[cfg(test)]
mod focus_tests {
    use super::*;
    #[test]
    fn avatar_return_requires_same_session_identity_and_settled_closed_owner() {
        let session = SectionSession {
            user_id: "u".into(),
            epoch: 3,
        };
        let target = AvatarReturn {
            id: "a".into(),
            session: session.clone(),
            identity: 7,
        };
        let mut state = State {
            session: Some(session),
            avatar_identity: 7,
            ..Default::default()
        };
        assert!(target.current(&state, false));
        assert!(!target.current(&state, true));
        state.avatar_pending = true;
        assert!(!target.current(&state, false));
        state.avatar_pending = false;
        state.avatar_identity += 1;
        assert!(!target.current(&state, false));
        state.avatar_identity = 7;
        state.session.as_mut().unwrap().epoch += 1;
        assert!(!target.current(&state, false));
    }
}
