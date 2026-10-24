use super::*;
use crate::models::AgentStatus;
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};

#[component]
pub(super) fn ManagementSummary(controller: Controller) -> Element {
    rsx! {
        section {class:"settings-section",id:"settings-agent-management",
            h3 {"Agent management"}
            p {class:"ui-secondary","Terminate and restore agents, including bulk selections. Termination removes the workspace; restore retains history but creates an empty workspace."}
            div {class:"ui-actions",
                ActionButton {label:"Manage agents",onclick:move |_|controller.request(ManagementIntent::Open)}
                ActionButton {label:"Stop all agents",onclick:move |_|controller.request(ManagementIntent::StopAll)}
                ActionButton {label:"Clear all pending inboxes",tone:ButtonTone::Danger,onclick:move |_|controller.request(ManagementIntent::ClearPending)}
            }
        }
    }
}
#[component]
pub(super) fn ManagementDialogs(mut controller: Controller) -> Element {
    let state = controller.state.read();
    let open = state.open;
    let pending = state.pending.is_some();
    let confirmation = state.confirmation.clone();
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
    let selected = state.selected.clone();
    let loading = state.loading;
    let error = state.error.clone();
    let results = state.results.clone();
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
        if open {
            DialogFrame {id:"production-agent-management",title:"Manage agents",class:"loadout-dialog",on_close:move |_|{if controller.state.peek().pending.is_none(){controller.state.write().open=false;}},
                p {class:"ui-secondary","Selection is local. Each bulk request runs independently and reports partial failures. Restoring never recovers old workspace files."}
                div {class:"ui-actions",
                    ActionButton {label:"Refresh agents",disabled:pending || loading,onclick:move |_|controller.load()}
                    ActionButton {label:"Terminate selected",disabled:pending || selected_live.is_empty(),tone:ButtonTone::Danger,onclick:move |_|controller.request(ManagementIntent::Terminate(selected_live.clone()))}
                    ActionButton {label:"Restore selected",disabled:pending || selected_dead.is_empty(),onclick:move |_|controller.request(ManagementIntent::Restore(selected_dead.clone()))}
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
                                ActionButton {label:"Restore",disabled:pending,onclick:{let id=id.clone();move |_|controller.request(ManagementIntent::Restore(vec![id.clone()]))}}
                            }else{
                                ActionButton {label:"Edit avatar",disabled:pending,onclick:{let id=id.clone();move |_|controller.request(ManagementIntent::EditAvatar(id.clone()))}}
                                ActionButton {label:"Terminate",disabled:pending,tone:ButtonTone::Danger,onclick:{let id=id.clone();move |_|controller.request(ManagementIntent::Terminate(vec![id.clone()]))}}
                            }
                        }
                    }
                }
            }
        }
        if let Some(plan)=confirmation {
            DialogFrame {id:"production-management-confirm",title:match plan.action{Action::Terminate=>"Terminate agents?",Action::Restore=>"Restore agents?",Action::StopAll=>"Stop all agents?",Action::ClearPending=>"Clear all pending inboxes?"},class:"loadout-dialog",on_close:move |_|controller.state.write().confirmation=None,
                p {match plan.action {
                    Action::Terminate=>"Termination stops work, drains queued inbox/callbacks and removes the agent workspace. History is retained; later restore starts with an empty workspace.",
                    Action::Restore=>"Restore persistent agents with their retained history and an EMPTY workspace. Name collisions and the live-agent cap can prevent individual restores.",
                    Action::StopAll=>"Stop every live agent's current turn and fail its pending outbound callbacks. Agents and their queued inboxes remain; dispatcher is not paused.",
                    Action::ClearPending=>"Drain all pending inbox messages and fail related callbacks. This is not history deletion and does not pause the dispatcher.",
                }}
                if !plan.targets.is_empty(){p {"Targets: {plan.targets.join(\", \")}"}}
                div {class:"ui-actions",
                    ActionButton {label:"Cancel",onclick:move |_|controller.state.write().confirmation=None}
                    ActionButton {label:"Confirm operation",tone:ButtonTone::Danger,onclick:move |_|controller.execute()}
                }
            }
        }
        if !results.is_empty() {
            DialogFrame {id:"production-management-results",title:"Management results",class:"loadout-dialog",on_close:move |_|{if controller.state.peek().pending.is_none(){controller.state.write().results.clear();}},
                if pending {p {role:"status","Operation in progress…"}}
                div {class:"production-management-results",role:"status",
                    for (id,result) in results {
                        match result {Ok(message)=>rsx!{p {"{id}: {message}"}},Err(error)=>rsx!{p {class:"ui-error",role:"alert","{id}: {error}"}}}
                    }
                }
                ActionButton {label:"Close results",disabled:pending,onclick:move |_|controller.state.write().results.clear()}
            }
        }
    }
}
