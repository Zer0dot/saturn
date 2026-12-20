use super::*;
use crate::components::integrations::{mcp_form::McpAuthorize, slack::SlackPairing};
use crate::models::{AgentStatus, McpStatus};
use dioxus::prelude::*;
use saturn_app_client::{
    surfaces::settings::{InventoryView, SettingsData, SettingsIntent},
    ui::{ActionButton, ButtonTone, DialogFrame},
};

#[component]
pub(crate) fn InventoryActions(
    context: Context,
    data: SettingsData,
    session: u64,
    on_intent: EventHandler<SettingsIntent>,
    on_editor_request: EventHandler<EditorRequest>,
) -> Element {
    let mut target = use_signal(String::new);
    let agents = context
        .graph
        .read()
        .nodes
        .values()
        .filter(|n| {
            n.status != AgentStatus::Terminated && !n.is_ephemeral() && !n.id.starts_with("local-")
        })
        .map(|n| (n.id.clone(), n.title.clone()))
        .collect::<Vec<_>>();
    let id = target.read().clone();
    let target_valid = agents.iter().any(|a| a.0 == id);
    let create_id = id.clone();
    let slack_watchers = context
        .state
        .read()
        .integration_inventory
        .iter()
        .filter(|row| {
            row.kind == "watcher"
                && row
                    .diagnostics
                    .iter()
                    .any(|(key, value)| key == "slack_pairable" && value == "true")
        })
        .map(|row| (row.id.clone(), row.created_by_id.clone()))
        .collect::<Vec<_>>();
    let awaiting_grant = data
        .inventories
        .iter()
        .flat_map(|inventory| inventory.items.iter())
        .filter(|item| item.kind == "mcp" && item.status == "needs_authorization")
        .map(|item| (item.id.clone(), item.name.clone()))
        .collect::<Vec<_>>();
    rsx! {
        InventoryView { data, show_associations: true, on_intent, on_editor_request,
            toolbar_extra: rsx! {
                label { class: "settings-sr-only", r#for: "production-http-target", "New HTTP integration target" }
                select { id: "production-http-target", class: "ui-select", value: id.clone(), aria_label: "New HTTP integration target",
                    onchange: move |event| target.set(event.value()),
                    option { value: "", "Choose a live persistent agent" }
                    for (value, label) in agents { option { value, "{label}" } }
                }
                ActionButton { label: "Create HTTP integration", disabled: !target_valid,
                    onclick: move |_| { if context.in_session(session) { context.navigate(super::super::data::Destination::Editor(EditorRequest { kind: EditorKind::Http, item_id: String::new(), agent_id: Some(create_id.clone()) })); } } }
            },
            item_actions: move |id: String| rsx! {
                communication_grant::GrantControl { context, integration_id: id.clone(), session }
                for (_, agent) in slack_watchers.iter().filter(|(item, _)| *item == id) {
                    SlackPairing { key: "{session}:{agent}:{id}", agent_id: agent.clone(), integration_id: id.clone() }
                }
                if let Some((_, name)) = awaiting_grant.iter().find(|(item, _)| *item == id) {
                    McpAuthorize { integration_id: id.clone(), name: name.clone(), status: McpStatus::NeedsAuthorization }
                }
                ActionButton { label: "Delete integration definition…", tone: ButtonTone::Danger,
                    onclick: move |_| { if context.in_session(session) { context.confirm_integration(Mutation::Delete(id.clone())); } } }
            },
        }
    }
}

#[component]
pub(crate) fn Confirmation(context: Context, session: u64) -> Element {
    let state = context.state.read();
    let Some(mutation) = state.integration_confirmation.clone() else {
        return rsx! {};
    };
    let entry = state
        .integration_inventory
        .iter()
        .find(|row| row.id == mutation.id());
    let busy = state.life.busy(&mutation.target());
    let loading = state.integration_confirm_loading;
    let error = state.integration_error.clone();
    let name = entry
        .map(|row| row.name.clone())
        .unwrap_or_else(|| mutation.id().to_string());
    let names = entry.map(|row| row.agents.join(", ")).unwrap_or_default();
    let last = entry.is_some_and(|row| row.agents.len() <= 1);
    let detaching = matches!(mutation, Mutation::Detach { .. });
    let retry = mutation.clone();
    drop(state);
    rsx! {
        DialogFrame { id:"production-integration-confirm", title:if detaching {"Remove integration attachment"} else {"Delete integration definition"}, class:"loadout-dialog",
            on_close: move |_| { if context.in_session(session) && !context.state.peek().life.any_pending() { let mut context = context; context.state.write().integration_confirmation = None; } },
            p { "{name}" }
            if loading { p { role:"status", "Verifying current membership…" } }
            else {
                p { "Current attached agent IDs: {names}" }
                if !detaching { p { "Deletes the entire definition for all attached agents, including trigger delivery. Unreferenced credentials are reaped; credentials still used by another definition are retained." } }
                else if last { p { "This is the last attachment. Removing it deletes the definition immediately; unreferenced credentials are reaped and an in-flight watcher is cancelled. No grace period." } }
                else { p { "Only this agent’s attachment is removed. The definition and credentials continue for other attached agents." } }
            }
            if let Some(error) = &error { p { class:"ui-error", role:"alert", "{error}" } }
            div { class:"ui-actions",
                ActionButton { label:"Cancel", disabled:busy, onclick:move |_| { if context.in_session(session) && !context.state.peek().life.any_pending() { let mut context = context; context.state.write().integration_confirmation = None; } } }
                if error.is_some() { ActionButton { label:"Refresh impact", disabled:busy, onclick:move |_| { if context.in_session(session) { context.confirm_integration(retry.clone()); } } } }
                ActionButton { label:if detaching {"Confirm remove attachment"} else {"Confirm delete definition"}, tone:ButtonTone::Danger, disabled:busy || loading || error.is_some(), busy,
                    onclick:move |_| { if context.in_session(session) { context.apply_integration_mutation(); } } }
            }
        }
    }
}
