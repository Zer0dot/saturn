use super::super::lifecycle::Target;
use super::*;
use crate::models::ToastKind;
use crate::net::api;
use dioxus::prelude::*;

impl Context {
    pub(in crate::production::configuration) fn confirm_integration(mut self, mutation: Mutation) {
        if !self.session_ready() || self.state.peek().life.any_pending() {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            state.integration_confirmation = Some(mutation.clone());
            state.integration_confirm_loading = true;
            state.integration_error = None;
            state
                .life
                .begin_read(Target::Integration("confirmation".into()))
        };
        spawn(async move {
            if !self.valid(&ticket, false) {
                return;
            }
            let result = api::fetch_integration_inventory().await;
            if !self.valid(&ticket, false)
                || self.state.peek().integration_confirmation.as_ref() != Some(&mutation)
            {
                return;
            }
            let mut state = self.state.write();
            state.integration_confirm_loading = false;
            match result {
                Ok(rows) if rows.iter().any(|row| row.id == mutation.id()) => state.integration_inventory = rows,
                Ok(_) => state.integration_error = Some("Definition no longer exists. Cancel and refresh the inventory.".into()),
                Err(_) => state.integration_error = Some("Could not verify current membership and deletion impact. Retry before confirming.".into()),
            }
        });
    }

    pub(in crate::production::configuration) fn apply_integration_mutation(mut self) {
        if !self.session_ready() {
            return;
        }
        let (mutation, ticket) = {
            let mut state = self.state.write();
            if state.integration_confirm_loading || state.integration_error.is_some() {
                return;
            }
            let Some(mutation) = state.integration_confirmation.clone() else {
                return;
            };
            let Some(ticket) = state.life.begin_write(mutation.target()) else {
                return;
            };
            (mutation, ticket)
        };
        spawn(async move {
            if !self.before_write(&ticket) {
                return;
            }
            let result = match &mutation {
                Mutation::Delete(id) => api::delete_integration_definition(id)
                    .await
                    .map(|_| "deleted".to_string()),
                Mutation::Detach { agent, id } => api::detach_agent_integration(agent, id)
                    .await
                    .map(|outcome| outcome.status),
            };
            if !self.valid(&ticket, true) {
                return;
            }
            let canonical = api::fetch_integration_inventory().await;
            if !self.valid(&ticket, true) {
                return;
            }
            let success = result.as_ref().is_ok_and(|status| {
                canonical.as_ref().is_ok_and(|rows| {
                    if status == "deleted" {
                        !rows.iter().any(|row| row.id == mutation.id())
                    } else if let Mutation::Detach { agent, id } = &mutation {
                        !rows
                            .iter()
                            .any(|row| &row.id == id && row.agents.contains(agent))
                    } else {
                        false
                    }
                })
            });
            {
                let mut state = self.state.write();
                state.life.finish_write(&ticket, success);
                if success {
                    state.integration_confirmation = None;
                    state.integration_error = None;
                } else {
                    state.integration_error = Some("Operation or canonical refresh failed. No success assumed. Cancel, refresh and verify before retrying.".into());
                }
            }
            if success {
                // Announced on the shared expiring stack (#512), never as a
                // persistent Settings status line.
                if let Ok(mut toasts) = self.toasts.try_write() {
                    toasts.push(
                        ToastKind::Success,
                        if result.as_deref() == Ok("deleted") {
                            "Integration definition deleted."
                        } else {
                            "Attachment removed. Other agents keep the definition."
                        },
                    );
                }
                self.load_integration_inventory();
                let ids = self.state.peek().agents.keys().cloned().collect::<Vec<_>>();
                for id in ids {
                    self.load_agent(id, true);
                }
            }
        });
    }
}
