use dioxus::prelude::*;

use super::McpAuthorize;
use crate::components::shell::ModalBackdrop;
use crate::models::McpStatus;
use crate::net::api;

fn awaiting(kind: &str, status: &str) -> bool {
    kind == "mcp" && status == "needs_authorization"
}

fn take_handoff() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let location = window.location();
    if location.hash().as_deref() != Ok("#mcp-setup") {
        return false;
    }
    if let Ok(history) = window.history() {
        let state = history.state().unwrap_or_default();
        let _ = history.replace_state_with_url(&state, "", Some("#"));
    }
    true
}

#[component]
pub fn DesktopHandoff() -> Element {
    let mut open = use_signal(take_handoff);
    if !open() {
        return rsx! {};
    }
    rsx! { PendingClients { on_close: move |_| open.set(false) } }
}

#[component]
fn PendingClients(on_close: EventHandler<()>) -> Element {
    let mut inventory = use_resource(api::fetch_integration_inventory);
    let rows = inventory.read();
    rsx! {
        ModalBackdrop { on_close,
            section { class: "w-[min(32rem,94vw)] max-h-[85vh] overflow-auto rounded-lg bg-gray-950 p-4 text-gray-200 space-y-3", role: "dialog", aria_label: "MCP integrations",
                div { class: "flex items-center justify-between gap-3",
                    strong { "MCP integrations" }
                    button { onclick: move |_| inventory.restart(), "Refresh" }
                    button { onclick: move |_| on_close.call(()), "Close" }
                }
                match rows.as_ref() {
                    None => rsx! { "Loading…" },
                    Some(Err(_)) => rsx! { "Reopen Saturn with saturn --browser and retry." },
                    Some(Ok(items)) => {
                        let pending = items.iter().filter(|row| awaiting(&row.kind, &row.status)).collect::<Vec<_>>();
                        rsx! {
                            if pending.is_empty() { "No pending authorizations in this canvas." }
                            for row in pending {
                                McpAuthorize { key: "{row.id}", integration_id: row.id.clone(), name: row.name.clone(), status: McpStatus::NeedsAuthorization }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_handoff_offers_only_pending_mcp_clients() {
        assert!(super::awaiting("mcp", "needs_authorization"));
        assert!(!super::awaiting("mcp", "pending_credentials"));
        assert!(!super::awaiting("mcp", "connected"));
        assert!(!super::awaiting("http", "needs_authorization"));
    }
}
