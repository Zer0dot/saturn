use super::*;

impl Controller {
    pub(super) fn execute(mut self) {
        let Some(session) = self
            .state
            .peek()
            .session
            .clone()
            .filter(|session| self.live(session))
        else {
            return;
        };
        if self.state.peek().pending.is_some() {
            return;
        }
        let Some(plan) = self.state.write().confirmation.take() else {
            return;
        };
        let ticket = {
            let mut state = self.state.write();
            state.generation = state.generation.wrapping_add(1);
            state.loading = false;
            let ticket = state.generation;
            state.pending = Some(ticket);
            state.results.clear();
            state.error = None;
            ticket
        };
        self.spawn_owned(async move {
            if !self.current(&session, ticket) {
                return;
            }
            let mut affected = Vec::new();
            match plan.action {
                Action::Terminate | Action::Restore | Action::RetryFailed => {
                    for id in &plan.targets {
                        if !self.current(&session, ticket) {
                            return;
                        }
                        if !self.capable(plan.action, id) {
                            self.state.write().results.push((
                                id.clone(),
                                Err("Target changed before dispatch; no request sent".into()),
                            ));
                            continue;
                        }
                        let response = if plan.action == Action::Terminate {
                            api::terminate_agent(id).await
                        } else if plan.action == Action::Restore {
                            api::restore_agent(id).await
                        } else {
                            api::retry_agent(id).await
                        };
                        if !self.current(&session, ticket) {
                            return;
                        }
                        let response = match response {
                            Ok(()) => {
                                if plan.action != Action::RetryFailed {
                                    affected.push(id.clone());
                                }
                                Ok(if plan.action == Action::Terminate {
                                    "Terminated; history retained, workspace removed".into()
                                } else if plan.action == Action::Restore {
                                    "Restored with an empty workspace".into()
                                } else {
                                    "Retry requested".into()
                                })
                            }
                            Err(error)
                                if plan.action == Action::Terminate
                                    && error.contains("already_terminated") =>
                            {
                                affected.push(id.clone());
                                Ok("Already terminated".into())
                            }
                            Err(error)
                                if plan.action == Action::Restore
                                    && error.contains("not_terminated") =>
                            {
                                Ok("Already live; not restored again".into())
                            }
                            Err(error) => Err(if plan.action == Action::Restore {
                                api::restore_error_message(&error)
                            } else if plan.action == Action::Terminate {
                                format!("Terminate failed: {error}")
                            } else {
                                format!("Retry failed: {error}")
                            }),
                        };
                        self.state.write().results.push((id.clone(), response));
                    }
                }
                Action::StopAll => {
                    let result = api::stop_all().await.map(|result| {
                        format!(
                            "Stopped {} agents; {} pending callbacks failed",
                            result.stopped, result.obligations_failed_total
                        )
                    });
                    if !self.current(&session, ticket) {
                        return;
                    }
                    self.state
                        .write()
                        .results
                        .push(("Canvas stop".into(), result));
                }
                Action::ClearPending => {
                    let result=api::clear_all().await.map(|result|format!("Cleared {} queued messages from {} agents; {} outbound, {} user and {} inbound callbacks failed; {} forks auto-terminated",result.messages_deleted_total,result.agents_cleared,result.outbound_callbacks_failed,result.awaiting_user_callbacks_failed,result.inbound_callbacks_failed,result.auto_terminated_forks));
                    if !self.current(&session, ticket) {
                        return;
                    }
                    self.state
                        .write()
                        .results
                        .push(("Canvas inbox clear".into(), result));
                }
            }
            if !self.current(&session, ticket) {
                return;
            }
            let results = {
                let mut state = self.state.write();
                state.pending = None;
                for id in &affected {
                    state.selected.remove(id);
                }
                // Every completed operation reports through the shared expiring
                // notification stack; nothing remains as a permanent panel.
                std::mem::take(&mut state.results)
            };
            if !results.is_empty() {
                let kind = if results.iter().any(|(_, result)| result.is_err()) {
                    crate::models::ToastKind::Error
                } else {
                    crate::models::ToastKind::Success
                };
                let message = results
                    .into_iter()
                    .map(|(id, result)| format!("{id}: {}", result.unwrap_or_else(|error| error)))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.on_notice.call((kind, message));
            }
            if !affected.is_empty() && self.live(&session) {
                self.on_committed.call(ManagementCommitted {
                    session: session.clone(),
                    selected_at_request: plan.selected,
                    affected_ids: affected,
                });
            }
            if self.live(&session) {
                self.load();
            }
        });
    }
}
