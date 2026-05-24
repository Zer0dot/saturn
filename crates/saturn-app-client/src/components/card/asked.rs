//! "Asked" tab on the agent panel — surfaces every question asked of this
//! agent in the session, from any user or agent. Path E of the
//! ephemeral-chat-surfacing exploration; see
//! `visualizer-claude/specs/asked-questions-tab.md`.

use dioxus::prelude::*;

use crate::helpers::format::{friendly_callback_reason, relative_time, truncate_text};
use crate::models::{
    AgentNode, Asker, AskedQuestion, AskedQuestionStatus, AskedQuestionsState, CurrentUserState,
    GraphState, UsersState,
};

#[component]
pub fn AskedQuestionsView(agent_id: String) -> Element {
    let asked = use_context::<Signal<AskedQuestionsState>>();
    let graph = use_context::<Signal<GraphState>>();
    let users = use_context::<Signal<UsersState>>();
    let current_user = use_context::<Signal<CurrentUserState>>();

    // Subscribe to this target's invalidation counter — re-renders only on
    // updates affecting *this* agent, not every callback in the session.
    let _inv = asked
        .read()
        .invalidations
        .get(&agent_id)
        .copied()
        .unwrap_or(0);

    let entries: Vec<AskedQuestion> = asked
        .read()
        .by_target
        .get(&agent_id)
        .cloned()
        .unwrap_or_default();

    if entries.is_empty() {
        return rsx! {
            div {
                class: "p-6 text-center text-xs text-gray-500 italic",
                "No questions have been asked of this agent yet."
            }
        };
    }

    // Most recent first.
    let mut entries_sorted = entries;
    entries_sorted.sort_by(|a, b| {
        b.asked_at
            .partial_cmp(&a.asked_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let me_id = current_user.read().user.as_ref().map(|u| u.id.clone());

    rsx! {
        div {
            class: "h-full overflow-y-auto p-3 space-y-3",
            for q in entries_sorted {
                AskedQuestionCard {
                    key: "{q.callback_id}",
                    question: q,
                    me_id: me_id.clone(),
                    graph_snapshot: graph,
                    users_snapshot: users,
                }
            }
        }
    }
}

#[component]
fn AskedQuestionCard(
    question: AskedQuestion,
    me_id: Option<String>,
    graph_snapshot: Signal<GraphState>,
    users_snapshot: Signal<UsersState>,
) -> Element {
    let (asker_label, asker_color, is_me) = match &question.asker {
        Asker::User(uid) => {
            let label = users_snapshot
                .read()
                .users
                .get(uid)
                .map(|u| u.display_name.clone())
                .unwrap_or_else(|| truncate_text(uid, 8));
            let color = crate::helpers::color::user_color(uid).to_string();
            let me = me_id.as_deref() == Some(uid.as_str());
            (label, color, me)
        }
        Asker::Agent(aid) => {
            let label = graph_snapshot
                .read()
                .nodes
                .get(aid)
                .map(|n: &AgentNode| n.title.clone())
                .unwrap_or_else(|| truncate_text(aid, 8));
            (label, "#94a3b8".to_string(), false)
        }
    };

    let asker_kind_label = match &question.asker {
        Asker::User(_) if is_me => "you",
        Asker::User(_) => "user",
        Asker::Agent(_) => "agent",
    };

    let asked_seconds = question.asked_at / 1000.0;
    let asked_relative = relative_time(asked_seconds);

    rsx! {
        div {
            class: "rounded border border-gray-700 bg-gray-800/60 overflow-hidden",

            // Header: asker + when asked.
            div {
                class: "flex items-center justify-between px-3 py-1.5 bg-gray-800 border-b border-gray-700 text-xs",
                div {
                    class: "flex items-center gap-1.5 min-w-0",
                    span {
                        class: "font-medium truncate",
                        style: "color: {asker_color};",
                        "{asker_label}"
                    }
                    span {
                        class: "text-gray-500",
                        "({asker_kind_label})"
                    }
                }
                span {
                    class: "text-gray-500 shrink-0",
                    "{asked_relative}"
                }
            }

            // Question body.
            div {
                class: "px-3 py-2 text-sm text-gray-200 whitespace-pre-wrap break-words",
                "{question.question}"
            }

            // Options echo, if any.
            if !question.options.is_empty() {
                div {
                    class: "px-3 pb-2 text-xs text-gray-400",
                    "Options: "
                    span { class: "text-gray-300", "{question.options.join(\", \")}" }
                }
            }

            // Status / answer block.
            StatusBlock { status: question.status }
        }
    }
}

#[component]
fn StatusBlock(status: AskedQuestionStatus) -> Element {
    match status {
        AskedQuestionStatus::Pending => rsx! {
            div {
                class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40 text-xs text-blue-300 italic flex items-center gap-2",
                span { class: "inline-block w-1.5 h-1.5 rounded-full bg-blue-400 animate-pulse" }
                "thinking…"
            }
        },
        AskedQuestionStatus::Resolved { response, options, at } => {
            let at_seconds = at / 1000.0;
            let at_rel = relative_time(at_seconds);
            rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-gray-900/40",
                    div {
                        class: "flex items-center justify-between text-[10px] text-gray-500 mb-1",
                        span { class: "uppercase tracking-wide text-green-400/80", "answered" }
                        span { "{at_rel}" }
                    }
                    div {
                        class: "text-sm text-gray-100 whitespace-pre-wrap break-words",
                        "{response}"
                    }
                    if !options.is_empty() {
                        div {
                            class: "mt-1 text-[10px] text-gray-500",
                            "from options: {options.join(\", \")}"
                        }
                    }
                }
            }
        }
        AskedQuestionStatus::Failed { reason, at } => {
            let at_seconds = at / 1000.0;
            let at_rel = relative_time(at_seconds);
            let friendly = friendly_callback_reason(&reason).to_string();
            rsx! {
                div {
                    class: "px-3 py-2 border-t border-gray-700 bg-red-950/30",
                    div {
                        class: "flex items-center justify-between text-[10px] text-gray-500 mb-1",
                        span { class: "uppercase tracking-wide text-red-400/80", "failed" }
                        span { "{at_rel}" }
                    }
                    div {
                        class: "text-sm text-red-200",
                        "{friendly}"
                    }
                }
            }
        }
    }
}
