use super::*;

impl Controller {
    pub(super) fn execute(mut self, session: SectionSession, plan: Plan) {
        let ticket = {
            let mut state = self.state.write();
            state.generation = state.generation.wrapping_add(1);
            state.loading = false;
            state.pending = Some(state.generation);
            state.error = None;
            state.generation
        };
        self.spawn_owned(async move {
            if !self.current(&session, ticket) {
                return;
            }
            let mut affected = Vec::new();
            let mut results = Vec::new();
            match plan.action {
                Action::StopAll => {
                    let result = api::stop_all().await.map(|result| {
                        format!(
                            "Stopped {} agents; {} pending callbacks failed",
                            result.stopped, result.obligations_failed_total
                        )
                    });
                    results.push(("Canvas stop".to_owned(), result));
                }
                Action::ClearPending => {
                    let result = api::clear_all().await.map(|result| {
                        format!(
                            "Cleared {} queued messages from {} agents; {} outbound, {} user and \
                             {} inbound callbacks failed; {} forks auto-terminated",
                            result.messages_deleted_total,
                            result.agents_cleared,
                            result.outbound_callbacks_failed,
                            result.awaiting_user_callbacks_failed,
                            result.inbound_callbacks_failed,
                            result.auto_terminated_forks
                        )
                    });
                    results.push(("Canvas inbox clear".to_owned(), result));
                }
                action @ (Action::Terminate | Action::Restore | Action::RetryFailed) => {
                    for id in &plan.targets {
                        if !self.current(&session, ticket) {
                            return;
                        }
                        if !self.capable(action, id) {
                            results.push((
                                id.clone(),
                                Err("Target changed before dispatch; no request sent".into()),
                            ));
                            continue;
                        }
                        let response = match action {
                            Action::Terminate => api::terminate_agent(id).await,
                            Action::Restore => api::restore_agent(id).await,
                            Action::RetryFailed => api::retry_agent(id).await,
                            Action::StopAll | Action::ClearPending => unreachable!(),
                        };
                        if !self.current(&session, ticket) {
                            return;
                        }
                        let (left_live_set, result) = outcome(action, response);
                        if left_live_set {
                            affected.push(id.clone());
                        }
                        results.push((id.clone(), result));
                    }
                }
            }
            if !self.current(&session, ticket) {
                return;
            }
            {
                let mut state = self.state.write();
                state.pending = None;
                for id in &affected {
                    state.selected.remove(id);
                }
            }
            // Results surface only as expiring notices, never a permanent panel.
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

/// Whether the target changed membership (terminated or restored), and its notice.
pub(super) fn outcome(
    action: Action,
    response: Result<(), String>,
) -> (bool, Result<String, String>) {
    match (action, response) {
        (Action::Terminate, Ok(())) => (
            true,
            Ok("Terminated; history retained, workspace removed".into()),
        ),
        (Action::Terminate, Err(error)) if error.contains("already_terminated") => {
            (true, Ok("Already terminated".into()))
        }
        (Action::Terminate, Err(error)) => (false, Err(format!("Terminate failed: {error}"))),
        (Action::Restore, Ok(())) => (true, Ok("Restored with an empty workspace".into())),
        (Action::Restore, Err(error)) if error.contains("not_terminated") => {
            (false, Ok("Already live; not restored again".into()))
        }
        (Action::Restore, Err(error)) => (false, Err(api::restore_error_message(&error))),
        (Action::RetryFailed, Ok(())) => (false, Ok("Retry requested".into())),
        (Action::RetryFailed, Err(error)) => (false, Err(format!("Retry failed: {error}"))),
        (Action::StopAll | Action::ClearPending, _) => unreachable!(),
    }
}
