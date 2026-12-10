use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::ToolApprovalChoice;

use crate::models::{AskUserState, CurrentUserState, ToastKind, ToastState};
use crate::net::api;

#[derive(Clone, Copy)]
pub(crate) struct ToolApprovals {
    pending: Signal<AskUserState>,
    user: Signal<CurrentUserState>,
    toasts: Signal<ToastState>,
}

pub(crate) fn use_tool_approvals() -> ToolApprovals {
    ToolApprovals {
        pending: use_context(),
        user: use_context(),
        toasts: use_context(),
    }
}

impl ToolApprovals {
    pub(crate) fn decide(mut self, callback_id: String, decision: ToolApprovalChoice) {
        let Some(user_id) = self.user.peek().user.as_ref().map(|user| user.id.clone()) else {
            return;
        };
        let Some((agent_id, revision)) = self
            .pending
            .write()
            .claim_tool_approval(&callback_id, &user_id)
        else {
            return;
        };
        dioxus::core::spawn_forever(async move {
            let current = || {
                self.user
                    .try_peek()
                    .is_ok_and(|state| state.user.as_ref().is_some_and(|user| user.id == user_id))
                    && self.pending.try_peek().is_ok_and(|pending| {
                        pending.tool_approval_is_current(&callback_id, &user_id, revision)
                    })
            };
            if !current() {
                return;
            }
            let result = api::decide_tool_approval(&agent_id, &callback_id, decision).await;
            // Successful decisions settle via the same callback SSE as other requests.
            if result.is_err() && current() {
                self.pending.write().release_submit(&callback_id);
                if let Ok(mut toasts) = self.toasts.try_write() {
                    toasts.push(
                        ToastKind::Error,
                        "Tool approval decision was not confirmed.",
                    );
                }
            }
        });
    }
}

#[component]
pub(crate) fn ToolApprovalControls(callback_id: String, preview: String) -> Element {
    let approvals = use_tool_approvals();
    let submitting = approvals.pending.read().submitting.contains(&callback_id);
    let allow_id = callback_id.clone();
    let button_class = "px-2 py-1 border border-gold/40 rounded-sm text-xs text-cream cursor-pointer hover:bg-gold/10 disabled:opacity-50 disabled:cursor-not-allowed";
    rsx! {
        div { "data-tool-approval": callback_id.clone(),
            pre { class: "text-gray-200 text-xs mb-2", style: "white-space: pre-wrap; overflow-wrap: anywhere;", "{preview}" }
            div { class: "flex flex-wrap gap-2",
                button { r#type: "button", class: button_class, disabled: submitting,
                    onclick: move |_| approvals.decide(allow_id.clone(), ToolApprovalChoice::AllowOnce),
                    "Allow once"
                }
                button { r#type: "button", class: button_class, disabled: submitting,
                    onclick: move |_| approvals.decide(callback_id.clone(), ToolApprovalChoice::Deny),
                    "Deny"
                }
            }
            if submitting {
                p { role: "status", class: "text-gray-400 text-xs mt-1", "Submitting decision…" }
            }
        }
    }
}
