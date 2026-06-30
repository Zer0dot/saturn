use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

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
    ask_user.write().pending.retain(|q| q.callback_id != id);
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
    // Only toast when the ask is for *this* user — questions targeted at
    // someone else still arrive on our SSE stream (multiplayer), but
    // notifying us would be noise. `target_user: None` means "anyone can
    // answer," so we DO want the toast in that case.
    let my_id = current_user.read().user.as_ref().map(|u| u.id.clone());
    let for_me = match (&target_user, &my_id) {
        (None, _) => true,
        (Some(tid), Some(mid)) => tid == mid,
        (Some(_), None) => false,
    };
    if for_me {
        let msg = ask_user_toast_message(&agent_title, purpose.as_deref(), sub_questions.len());
        toasts.write().push(ToastKind::Info, msg);
    }
    let q = PendingQuestion {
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
    ask_user.write().pending.push(q);
}

/// Toast copy for an incoming `ask_user`. A `*_credential` purpose takes
/// precedence (masked-input request); otherwise a batched ask (2+ sub-questions)
/// reads "N questions" and a single ask reads "a question".
fn ask_user_toast_message(
    agent_title: &str,
    purpose: Option<&str>,
    sub_question_count: usize,
) -> String {
    let is_credential = purpose.is_some_and(|p| p.ends_with("_credential"));
    if is_credential {
        format!("{agent_title} is requesting a credential \u{1F512}")
    } else if sub_question_count > 1 {
        format!("{agent_title} is asking you {sub_question_count} questions")
    } else {
        format!("{agent_title} is asking you a question")
    }
}

pub(super) fn handle_user_callback_fulfilled(ctx: SseSignals, user_id: String, response: String) {
    // Only toast if the recipient is the *current* user — other users' asks
    // also stream through this event in multiplayer.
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

    #[test]
    fn single_question_toast() {
        // 0 or 1 sub-questions both render the singular copy.
        assert_eq!(
            ask_user_toast_message("Atlas", None, 0),
            "Atlas is asking you a question"
        );
        assert_eq!(
            ask_user_toast_message("Atlas", None, 1),
            "Atlas is asking you a question"
        );
    }

    #[test]
    fn batched_question_toast_uses_count() {
        assert_eq!(
            ask_user_toast_message("Atlas", None, 3),
            "Atlas is asking you 3 questions"
        );
    }

    #[test]
    fn credential_purpose_overrides_batch_count() {
        // A credential purpose wins even when sub-questions would otherwise
        // trigger the batched copy.
        assert_eq!(
            ask_user_toast_message("Atlas", Some("integration_credential"), 4),
            "Atlas is requesting a credential \u{1F512}"
        );
    }
}
