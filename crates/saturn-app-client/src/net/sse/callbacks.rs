use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;
use crate::net::github_grant::{GithubGrantStatus, PURPOSE};

pub(super) fn handle_callback_created(ctx: SseSignals, id: String, from: String, to: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(edge) = g.find_edge_mut(&from, &to) {
        edge.pending_callbacks.insert(id);
    }
}

pub(super) fn handle_callback_cleanup(ctx: SseSignals, id: String) {
    let SseSignals {
        mut graph,
        mut ask_user,
        ..
    } = ctx;
    let mut g = graph.write();
    for edge in g.edges.values_mut() {
        edge.pending_callbacks.remove(&id);
    }
    drop(g);
    ask_user.write().remove_pending(&id);
}

pub(crate) async fn refresh_pending_questions(
    mut ask_user: Signal<AskUserState>,
    graph: Signal<GraphState>,
    current_user: Signal<CurrentUserState>,
    github_grant: GithubGrantStatus,
) -> Result<(), String> {
    let my_id = current_user
        .read()
        .user
        .as_ref()
        .map(|user| user.id.clone());
    let refresh = ask_user.write().begin_refresh(my_id.as_deref());
    let callbacks = crate::net::api::fetch_pending_callbacks().await?;
    if current_user.read().user.as_ref().map(|user| &user.id) != my_id.as_ref() {
        return Ok(());
    }
    let graph = graph.read();
    let questions = callbacks
        .into_iter()
        .filter_map(|callback| {
            let agent_id = callback.asker.id.as_deref()?;
            let title = graph
                .nodes
                .get(agent_id)
                .map(|node| node.title.clone())
                .unwrap_or_else(|| agent_id[..8.min(agent_id.len())].to_string());
            callback.into_question(title)
        })
        .collect();
    drop(graph);
    ask_user
        .write()
        .reconcile_refresh(refresh, questions, my_id.as_deref());
    if ask_user
        .peek()
        .questions_for_user(my_id.as_deref())
        .iter()
        .any(|q| q.purpose.as_deref() == Some(PURPOSE))
    {
        github_grant.refresh_for_ask();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_ask_user(
    ctx: SseSignals,
    agent_id: String,
    agent_title: String,
    callback_id: String,
    question: String,
    options: Vec<String>,
    sub_questions: Vec<crate::models::SubQuestion>,
    target_user: Option<String>,
    purpose: Option<String>,
) {
    let SseSignals {
        mut ask_user,
        mut toasts,
        current_user,
        ..
    } = ctx;
    let now = js_sys::Date::now() / 1000.0;
    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let pending = PendingQuestion {
        agent_id,
        agent_title,
        callback_id,
        question,
        options,
        sub_questions,
        target_user,
        purpose,
        created_at: now,
    };
    let inserted = ask_user
        .write()
        .upsert_for_user(pending.clone(), my_id.as_deref());
    if inserted {
        if pending.purpose.as_deref() == Some(PURPOSE) {
            ctx.github_can_grant.refresh_for_ask();
        }
        toasts.write().push_agent(
            ToastKind::Info,
            ask_user_toast_message(&pending),
            pending.agent_id,
        );
    }
}

fn ask_user_toast_message(pending: &PendingQuestion) -> String {
    let action = if pending.is_tool_approval() {
        "requests tool approval"
    } else if pending
        .purpose
        .as_deref()
        .is_some_and(|purpose| purpose.ends_with("_credential"))
    {
        "requests a credential"
    } else {
        "is asking a question"
    };
    format!("{} {action}", pending.agent_title)
}

pub(super) fn handle_user_callback_fulfilled(ctx: SseSignals, user_id: String, response: String) {
    // Toast only for the current user — other users' asks share this event.
    let SseSignals {
        current_user,
        mut toasts,
        ..
    } = ctx;
    let is_me = current_user
        .read()
        .user
        .as_ref()
        .is_some_and(|u| u.id == user_id);
    if !is_me {
        return;
    }
    let preview = crate::helpers::format::truncate_text(&response, 140);
    toasts
        .write()
        .push(ToastKind::Success, format!("Answered: {preview}"));
}

pub(super) fn handle_user_callback_failed(ctx: SseSignals, user_id: String, reason: String) {
    let SseSignals {
        current_user,
        mut toasts,
        ..
    } = ctx;
    let is_me = current_user
        .read()
        .user
        .as_ref()
        .is_some_and(|u| u.id == user_id);
    if !is_me {
        return;
    }
    let friendly = crate::helpers::format::friendly_callback_reason(&reason);
    toasts
        .write()
        .push(ToastKind::Error, format!("Ask failed: {friendly}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending() -> PendingQuestion {
        PendingQuestion {
            agent_id: "agent-1".into(),
            agent_title: "Atlas".into(),
            callback_id: "callback-1".into(),
            question: "Which color?".into(),
            options: vec!["Gold".into(), "Blue".into()],
            sub_questions: vec![],
            target_user: Some("alice".into()),
            purpose: None,
            created_at: 1.0,
        }
    }

    #[test]
    fn single_question_notification_names_only_the_agent_and_action() {
        assert_eq!(
            ask_user_toast_message(&pending()),
            "Atlas is asking a question"
        );
    }

    #[test]
    fn batched_notification_omits_questions_and_options() {
        let mut question = pending();
        question.question.clear();
        question.options.clear();
        question.sub_questions = vec![
            SubQuestion {
                question: "Which color?".into(),
                options: vec!["Gold".into(), "Blue".into()],
            },
            SubQuestion {
                question: "Which size?".into(),
                options: vec!["Small".into(), "Large".into()],
            },
        ];
        assert_eq!(
            ask_user_toast_message(&question),
            "Atlas is asking a question"
        );
    }

    #[test]
    fn credential_notification_omits_prompt() {
        let mut question = pending();
        question.options.clear();
        question.purpose = Some("integration_credential".into());
        assert_eq!(
            ask_user_toast_message(&question),
            "Atlas requests a credential"
        );
    }
}
